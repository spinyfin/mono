use super::*;
use boss_protocol::{DRIVER_SLUG_AGY_3P, EffortLevel, ReasoningMode, StopReason};
use serde_json::Value;

const MODELS: &str = include_str!("testdata/claude_1.5.23/models.json");
const CAPTURES: [(&str, &str, &str); 2] = [
    (
        "claude-sonnet-5-5-high",
        include_str!("testdata/claude_1.5.23/sonnet-transcript.jsonl"),
        include_str!("testdata/claude_1.5.23/sonnet-hooks.jsonl"),
    ),
    (
        "claude-opus-5-5-high",
        include_str!("testdata/claude_1.5.23/opus-transcript.jsonl"),
        include_str!("testdata/claude_1.5.23/opus-hooks.jsonl"),
    ),
];

fn driver() -> AgyDriver {
    AgyDriver::new(AgyQuotaGroup::ThirdParty)
}

fn rows(text: &str) -> impl Iterator<Item = Value> + '_ {
    text.lines().map(|line| serde_json::from_str(line).unwrap())
}

#[test]
fn third_party_descriptor_is_inert_and_shares_the_harness() {
    let driver = driver();
    let descriptor = driver.descriptor();
    assert_eq!(descriptor.name, DRIVER_SLUG_AGY_3P);
    assert_eq!(descriptor.label, "Antigravity (Claude/GPT)");
    assert_eq!(descriptor.binary, "agy");
    assert!(descriptor.is_agy_harness());
    assert_eq!(descriptor.model_menu.engine_default, model_menu_3p::SONNET);
    assert!(descriptor.model_menu.design_investigation_model.is_none());
    assert!(descriptor.model_menu.investigation_routing.is_none());
    assert!(descriptor.model_menu.work_type_policy.is_none());
    assert_eq!(
        driver.capabilities().provided,
        AgyDriver::default().capabilities().provided
    );
    let registry = crate::DriverRegistry::default();
    assert!(registry.get(DRIVER_SLUG_AGY_3P).is_none());
    assert!(registry.get_for_guard(DRIVER_SLUG_AGY_3P).is_none());
    assert!(
        boss_protocol::DriverTrafficSplit::default()
            .share_for(DRIVER_SLUG_AGY_3P)
            .is_none()
    );
}

#[test]
fn menu_owns_exactly_the_captured_ids_and_resolvable_families() {
    let fixture: Value = serde_json::from_str(MODELS).unwrap();
    let runs = fixture["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 6);
    let driver = driver();
    let menu = &driver.descriptor().model_menu;
    let resolve = menu.resolve_model_effort.unwrap();
    for run in runs {
        let model = run["selection"]["requested"].as_str().unwrap();
        assert_eq!(run["selection"]["observed"], serde_json::json!([model]));
        assert_eq!(run["selection"]["status"], "matched");
        assert_eq!(run["planner_response"]["model"], model);
        assert!((menu.model_belongs_to_driver)(model));
        assert!(!(AGY_DESCRIPTOR.model_menu.model_belongs_to_driver)(model));
        assert_eq!(resolve(model, Some("max")).0, model);
        assert_eq!(resolve(model, None).1, model.rsplit('-').next());
    }
    for alias in ["sonnet", "opus", model_menu_3p::SONNET, model_menu_3p::OPUS, "SoNnEt"] {
        assert!((menu.model_belongs_to_driver)(alias));
        assert!(
            runs.iter()
                .any(|run| run["selection"]["requested"] == resolve(alias, None).0)
        );
        assert_eq!(resolve(alias, None).1, Some("medium"));
        assert_eq!(resolve(alias, Some("xhigh")).1, Some("high"));
    }
    for foreign in [
        "gemini-4-neon-high",
        "gpt-6-astra",
        "gpt-oss-120b-medium",
        "fable",
        "haiku",
        "claude-fable-5-5-high",
        "claude-haiku-5-5-low",
        "claude-sonnet-5-5-xhigh",
        "claude-opus-5-5-max",
        "claude-sonnet-5-5-preview",
        "sonnet-high",
        "claude-opus-5-4-high",
    ] {
        assert!(!(menu.model_belongs_to_driver)(foreign), "{foreign}");
        assert_eq!(resolve(foreign, Some("high")), (foreign.to_owned(), None));
    }
}

#[test]
fn every_reasoning_and_effort_pair_resolves_to_a_captured_id() {
    let driver = driver();
    let menu = &driver.descriptor().model_menu;
    for (reasoning, family) in [
        (ReasoningMode::Standard, model_menu_3p::SONNET),
        (ReasoningMode::Investigation, model_menu_3p::OPUS),
    ] {
        assert_eq!((menu.model_for_reasoning)(reasoning), family);
        for (level, rung) in [
            (EffortLevel::Trivial, "low"),
            (EffortLevel::Small, "medium"),
            (EffortLevel::Medium, "high"),
            (EffortLevel::Large, "high"),
            (EffortLevel::Max, "high"),
        ] {
            assert_eq!((menu.default_model_for_level)(level), model_menu_3p::SONNET);
            assert_eq!((menu.effort_value_for_level)(level), Some(rung));
            assert_eq!(
                menu.resolve_model_effort.unwrap()(family, Some(rung)),
                (format!("{family}-{rung}"), Some(rung))
            );
        }
    }
}

#[test]
fn launch_goldens_preserve_model_rungs_and_quote_the_launcher() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let environment = AgyProcessEnvironment::resolve(
        &root.join("run/process-home"),
        &root.join("run/control/agy.log"),
        &root.join("run/control/session-settings.json"),
        root.join("bin/agy"),
    )
    .unwrap();
    let fixture: Value = serde_json::from_str(MODELS).unwrap();
    for run in fixture["runs"].as_array().unwrap() {
        let model = run["selection"]["requested"].as_str().unwrap();
        let rung = model_menu_3p::model_id_rung(model).unwrap();
        let golden = include_str!("testdata/claude_1.5.23/launch.golden")
            .replace("{model}", model)
            .replace("{rung}", rung);
        let command = pane_command::build_agy_pane_command(&environment, &root.join("run/control"), model, Some(rung));
        assert_eq!(command.replace(root.to_str().unwrap(), "/capture"), golden);
        let conflicting = if rung == "low" { "high" } else { "low" };
        let command =
            pane_command::build_agy_pane_command(&environment, &root.join("run/control"), model, Some(conflicting));
        assert!(!command.contains("--effort"), "{command}");
        assert!(command.contains(&format!("--model '{model}'")));
    }
}

#[test]
fn spawn_refuses_foreign_and_unresolved_models_before_provisioning() {
    for model in [
        "gemini-4-neon-high",
        "gpt-6-astra",
        "fable",
        "haiku",
        "sonnet",
        "claude-opus-5-5",
    ] {
        let plan = driver().spawn_invocation(SpawnRequest {
            model,
            effort: Some("high"),
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: Some("unprovisioned"),
        });
        assert!(
            plan.command
                .contains("model must resolve to a captured Claude catalogue id")
        );
        assert!(!plan.command.contains("initial-prompt.py"));
    }
}

#[test]
fn captured_claude_transcripts_correlate_repeated_tools_and_preserve_denials() {
    let driver = driver();
    for (model, transcript, _) in CAPTURES {
        let mut session = driver.transcript_session().unwrap();
        let entries: Vec<_> = rows(transcript)
            .map(|row| session.normalize_transcript_entry(row))
            .collect();
        assert_eq!(
            entries
                .iter()
                .map(|row| row["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "user",
                "assistant",
                "tool_result",
                "assistant",
                "tool_result",
                "assistant",
                "tool_result",
                "assistant"
            ]
        );
        for (call, result) in [(1, 2), (3, 4), (5, 6)] {
            assert_eq!(entries[call]["model"], model);
            assert_eq!(entries[call]["content"][0]["name"], "Bash");
            assert_eq!(entries[result]["tool_name"], "Bash");
            assert_eq!(entries[result]["tool_input"], entries[call]["content"][0]["input"]);
            assert_eq!(entries[result]["is_error"], result == 6);
        }
        assert_eq!(entries[7]["content"][0]["text"], "PROBE_DONE");
        assert_eq!(driver.extract_error_from_transcript(&entries[..7]), None);
        assert_eq!(driver.extract_error_from_transcript(&entries), None);
        let refusal = rows(transcript).find(|row| row["status"] == "ERROR").unwrap();
        let error = refusal["error"].as_str().unwrap();
        assert_eq!(driver.classify_error(error), WorkerErrorClass::Indeterminate);
        assert!(driver.extract_provider_limit(error, 0).is_none());
    }
}

#[test]
fn captured_parent_stop_is_completed_only_after_the_tool_sequence() {
    let driver = driver();
    for (model, _, hooks) in CAPTURES {
        let mut session = driver.progress_session(&ProgressSessionConfig::default()).unwrap();
        let mut commands = Vec::new();
        let mut stops = Vec::new();
        for row in rows(hooks) {
            match session.normalize_progress_event(&row) {
                Ok(event) => {
                    match &event {
                        WorkerEvent::SessionStart { model: observed, .. } => {
                            assert_eq!(observed.as_deref(), Some(model))
                        }
                        WorkerEvent::PreToolUse {
                            tool_name, tool_input, ..
                        } => {
                            assert_eq!(tool_name, "Bash");
                            commands.push(tool_input["command"].as_str().unwrap().to_owned());
                        }
                        _ => {}
                    }
                    if let Some(end) = driver.turn_boundary(&event) {
                        assert_eq!(commands.len(), 3);
                        assert_eq!(end.reason, StopReason::Completed);
                        assert!(!end.continuation);
                        stops.push(end);
                    }
                }
                Err(NormalizeError::UnknownEvent(_)) => {}
                Err(error) => panic!("{error:?}: {row}"),
            }
        }
        assert_eq!(stops.len(), 1);
        assert_eq!(
            commands,
            [
                r#""$BOSS_BIN" task show probe-item"#,
                r#""$BOSS_BIN" propose done --outcome no-changes-needed --summary 'probe disposition recorded'"#,
                r#""$BOSS_BIN" comment reply probe-thread"#,
            ]
        );
    }
}
