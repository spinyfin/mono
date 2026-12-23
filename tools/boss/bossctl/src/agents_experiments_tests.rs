use super::experiments::{prompt_text, short_label, status_lines};
use super::*;
use boss_protocol::{
    ExecutionExperiments, ExperimentApplication, ExperimentFamily, ExperimentLaunch, FamilyEnrolmentStatus,
    FamilyExperiment, LaunchExperimentDirective, LaunchInstructionPayload, LaunchOptionsSummary, LaunchPromptState,
    LaunchPromptSummary,
};
use std::collections::BTreeMap;

fn arms(pairs: &[(&str, &str)]) -> Option<BTreeMap<String, String>> {
    Some(pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect())
}

fn launch(outcomes: &[(&str, Option<&str>)]) -> ExperimentLaunch {
    ExperimentLaunch {
        launch_id: 4,
        applications: outcomes
            .iter()
            .map(|(key, reason)| {
                (
                    (*key).to_owned(),
                    ExperimentApplication {
                        applied: reason.is_none(),
                        reason: reason.map(str::to_owned),
                        channel: None,
                    },
                )
            })
            .collect(),
    }
}

fn family(entries: &[(&str, FamilyEnrolmentStatus, Option<&str>)]) -> ExperimentFamily {
    ExperimentFamily {
        root_id: "task_root".to_owned(),
        report_eligible: true,
        first_execution_id: Some("exec_first".to_owned()),
        first_launch_arms: arms(&[("terse_worker_output", "treatment")]),
        experiments: entries
            .iter()
            .map(|(key, status, counted)| {
                (
                    (*key).to_owned(),
                    FamilyExperiment {
                        status: *status,
                        counted_arm: counted.map(str::to_owned),
                    },
                )
            })
            .collect(),
        unlisted_status: FamilyEnrolmentStatus::NotEnrolled,
    }
}

fn worker_state() -> LiveWorkerState {
    let mut state = LiveWorkerState::new_spawning(3, "exec_run", "opus", 0, None);
    state.name = "Riker".to_owned();
    state
}

#[test]
fn not_recorded_is_stated_in_every_surface() {
    let experiments = ExecutionExperiments::default();
    assert_eq!(short_label(&experiments), "exp=not_recorded");
    let lines = status_lines(&experiments).join("\n");
    assert!(lines.contains("experiments:   not recorded"), "{lines}");

    let state = worker_state();
    let row = format_live_state_short(&state, TmuxListEvidence::Missing);
    assert!(row.contains("  exp=not_recorded"), "{row}");
    let status = live_state_text(false, &state, None, None);
    assert!(status.contains("experiments:   not recorded"), "{status}");
}

#[test]
fn an_empty_recorded_arm_set_is_not_the_same_as_not_recorded() {
    let experiments = ExecutionExperiments {
        arms: arms(&[]),
        ..Default::default()
    };
    assert_eq!(short_label(&experiments), "exp=none");
    assert!(status_lines(&experiments)[0].contains("none (an arm set was recorded"));
}

#[test]
fn compact_label_lists_every_recorded_arm() {
    let experiments = ExecutionExperiments {
        arms: arms(&[("terse_worker_output", "treatment"), ("delta_rereview", "control")]),
        launch: Some(launch(&[
            ("terse_worker_output", None),
            ("delta_rereview", Some("control")),
        ])),
        family: None,
    };
    assert_eq!(short_label(&experiments), "exp=delta_rereview:C,terse_worker_output:T");
}

#[test]
fn an_applied_treatment_is_reported_as_applied() {
    let experiments = ExecutionExperiments {
        arms: arms(&[("terse_worker_output", "treatment")]),
        launch: Some(launch(&[("terse_worker_output", None)])),
        family: Some(family(&[(
            "terse_worker_output",
            FamilyEnrolmentStatus::Enrolled,
            Some("treatment"),
        )])),
    };
    let lines = status_lines(&experiments).join("\n");
    assert!(
        lines.contains("terse_worker_output: treatment, applied to this run's launch; family: counts as treatment in `boss cost experiment`"),
        "{lines}"
    );
    assert!(
        lines.contains("pr family:     task_root (in the cost report)"),
        "{lines}"
    );
    assert!(
        lines.contains("first launch exec_first drew: terse_worker_output=treatment"),
        "{lines}"
    );
    assert_eq!(short_label(&experiments), "exp=terse_worker_output:T");
}

#[test]
fn a_drawn_but_not_applied_treatment_says_why() {
    let experiments = ExecutionExperiments {
        arms: arms(&[("delta_rereview", "treatment")]),
        launch: Some(launch(&[("delta_rereview", Some("review_role"))])),
        family: Some(family(&[("delta_rereview", FamilyEnrolmentStatus::Mixed, None)])),
    };
    let lines = status_lines(&experiments).join("\n");
    assert!(
        lines.contains(
            "delta_rereview: treatment drawn, not applied: only applies to a specific review role; this run is not one"
        ),
        "{lines}"
    );
    assert!(lines.contains("family: mixed arms across launches"), "{lines}");
    // The list column flags it so the row cannot be read as "treated".
    assert_eq!(short_label(&experiments), "exp=delta_rereview:T!");
}

/// An unsplit family runs the treatment, so an unapplied one is flagged exactly
/// like an unapplied treatment; a family that cannot run it has nothing to flag.
#[test]
fn unsplit_and_not_eligible_have_their_own_codes_and_unapplied_unsplit_is_flagged() {
    let experiments = ExecutionExperiments {
        arms: arms(&[
            ("applied", "unsplit"),
            ("ineligible", "not_eligible"),
            ("unapplied", "unsplit"),
        ]),
        launch: Some(launch(&[
            ("applied", None),
            ("ineligible", Some("not_eligible")),
            ("unapplied", Some("review_role")),
        ])),
        family: None,
    };
    assert_eq!(short_label(&experiments), "exp=applied:U,ineligible:E,unapplied:U!");
    let lines = status_lines(&experiments).join("\n");
    assert!(
        lines.contains("applied: unsplit, applied to this run's launch"),
        "{lines}"
    );
    assert!(lines.contains("ineligible: not eligible"), "{lines}");
    assert!(
        lines.contains("unapplied: unsplit, not applied: only applies to a specific review role"),
        "{lines}"
    );
}

#[test]
fn a_treatment_without_launch_evidence_does_not_claim_an_outcome() {
    let experiments = ExecutionExperiments {
        arms: arms(&[("terse_worker_output", "treatment")]),
        launch: None,
        family: None,
    };
    let lines = status_lines(&experiments).join("\n");
    assert!(
        lines.contains("no launch record to say whether it was applied"),
        "{lines}"
    );
    assert_eq!(short_label(&experiments), "exp=terse_worker_output:T");
}

#[test]
fn family_only_experiments_and_ineligible_families_are_labelled() {
    let mut fam = family(&[("other_experiment", FamilyEnrolmentStatus::NotEnrolled, None)]);
    fam.report_eligible = false;
    let experiments = ExecutionExperiments {
        arms: None,
        launch: None,
        family: Some(fam),
    };
    let lines = status_lines(&experiments).join("\n");
    assert!(lines.contains("experiments:   not recorded"), "{lines}");
    assert!(lines.contains("not in the cost report"), "{lines}");
    assert!(
        lines.contains("other_experiment: not drawn by this run; family: not enrolled"),
        "{lines}"
    );
    assert!(!lines.contains("other experiments:"), "{lines}");
}

#[test]
fn family_unlisted_not_recorded_status_is_rendered() {
    let mut fam = family(&[]);
    fam.unlisted_status = FamilyEnrolmentStatus::NotRecorded;
    let experiments = ExecutionExperiments {
        arms: arms(&[]),
        launch: None,
        family: Some(fam),
    };
    let lines = status_lines(&experiments).join("\n");
    assert!(
        lines.contains("other experiments: family: launch arms not recorded for the family"),
        "{lines}"
    );
}

#[test]
fn hosted_pane_status_reports_unknown_experiments_when_execution_unreadable() {
    let pane = HostedPaneStatus {
        slot_id: 2,
        run_id: "exec_unreadable".to_owned(),
        crew_name: "Data".to_owned(),
        summary: None,
        task_title: None,
        state: HostedPaneState::Husk,
    };
    let text = hosted_pane_status_text(false, &pane, None, None);
    assert!(
        text.contains("experiments:   unknown (execution record could not be read)"),
        "{text}"
    );
}

#[test]
fn json_status_carries_the_structured_field() {
    let mut state = worker_state();
    state.experiments = ExecutionExperiments {
        arms: arms(&[("delta_rereview", "treatment")]),
        launch: Some(launch(&[("delta_rereview", Some("review_role"))])),
        family: Some(family(&[(
            "delta_rereview",
            FamilyEnrolmentStatus::Enrolled,
            Some("treatment"),
        )])),
    };
    let text = live_state_text(true, &state, None, None);
    let value: serde_json::Value = serde_json::from_str(text.trim()).expect("json");
    let exp = &value["experiments"];
    assert_eq!(exp["arms"]["delta_rereview"], "treatment");
    assert_eq!(exp["launch"]["applications"]["delta_rereview"]["applied"], false);
    assert_eq!(exp["launch"]["applications"]["delta_rereview"]["reason"], "review_role");
    assert_eq!(
        exp["family"]["experiments"]["delta_rereview"]["counted_arm"],
        "treatment"
    );
}

fn summary(arms_value: Option<BTreeMap<String, String>>, outcomes: &[(&str, Option<&str>)]) -> LaunchPromptSummary {
    LaunchPromptSummary {
        launch_id: 4,
        driver: "claude".to_owned(),
        model: "opus".to_owned(),
        transport: "tmux".to_owned(),
        created_at: "2026-12-01T00:00:00Z".to_owned(),
        prompt_bytes: 42,
        arms: arms_value,
        applications: launch(outcomes).applications,
        instruction_payload: None,
        instruction_payloads: Some(Vec::new()),
        experiment_directives: Some(Vec::new()),
        launch_options: None,
    }
}

#[test]
fn prompt_view_renders_recorded_channel_launch_options_and_driver_instructions() {
    let mut launch = summary(
        arms(&[
            ("terse_worker_output_instructions", "treatment"),
            ("blocking_waits", "treatment"),
            ("codex_review_sol", "treatment"),
        ]),
        &[
            ("terse_worker_output_instructions", None),
            ("blocking_waits", None),
            ("codex_review_sol", None),
        ],
    );
    // Use an arbitrary custom driver slug to prove rendering reads the
    // recorded channel rather than a hard-coded driver/key table.
    launch.driver = "codex-custom".to_owned();
    launch
        .applications
        .get_mut("terse_worker_output_instructions")
        .unwrap()
        .channel = Some("instructions".to_owned());
    launch.applications.get_mut("blocking_waits").unwrap().channel = Some("launch_option".to_owned());
    launch.applications.get_mut("codex_review_sol").unwrap().channel = Some("model".to_owned());
    launch.instruction_payload = Some("Do not narrate between tool calls.".to_owned());
    launch.instruction_payloads = Some(vec![LaunchInstructionPayload {
        channel: "developer_instructions".to_owned(),
        payload: "Do not narrate between tool calls.".to_owned(),
    }]);
    launch.experiment_directives = Some(vec![LaunchExperimentDirective {
        experiment: "terse_worker_output_instructions".to_owned(),
        version: Some("v2".to_owned()),
        directive: "Do not narrate between tool calls.".to_owned(),
        channel: "developer_instructions".to_owned(),
    }]);
    launch.launch_options = Some(LaunchOptionsSummary {
        lean_environment: false,
        codex_background_terminal_timeout_ms: Some(900_000),
        skip_prepush_checkleft_gate: true,
    });
    let body = "You are a reusable worker running one execution inside a dedicated repo workspace.\n";
    let text = prompt_text(
        "exec_1",
        None,
        LaunchPromptState::Recorded,
        Some(&launch),
        Some(body),
        false,
    );
    assert!(
        text.contains("execution exec_1 launch 4 (codex-custom / opus / tmux, 42 bytes"),
        "{text}"
    );
    assert!(
        text.contains("  terse_worker_output_instructions: treatment, applied (driver instruction channel)\n"),
        "{text}"
    );
    assert!(
        text.contains("  blocking_waits: treatment, applied (driver launch option)\n"),
        "{text}"
    );
    assert!(
        text.contains("  codex_review_sol: treatment, applied (model/effort routing)\n"),
        "{text}"
    );
    assert!(
        text.contains(
            "launch options:\n  codex_background_terminal_timeout_ms: 900000\n  skip_prepush_checkleft_gate: true\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "experiment directives:\n  terse_worker_output_instructions (v2): channel developer_instructions\n"
        ),
        "{text}"
    );
    assert!(
        text.contains(
            "Launch instructions (driver channel: developer_instructions):\nDo not narrate between tool calls.\n---\n"
        ),
        "{text}"
    );
    let (header, prompt) = text.split_once("\n---\n").expect("separator");
    assert!(!header.contains("You are a reusable worker"));
    assert_eq!(prompt, body);
}

#[test]
fn prompt_view_renders_prompt_channel_and_legacy_unrecorded_channel() {
    let mut launch = summary(
        arms(&[
            ("terse_worker_output_instructions", "treatment"),
            ("legacy_exp", "treatment"),
        ]),
        &[("terse_worker_output_instructions", None), ("legacy_exp", None)],
    );
    launch.driver = "agy".to_owned();
    launch
        .applications
        .get_mut("terse_worker_output_instructions")
        .unwrap()
        .channel = Some("prompt".to_owned());
    let body = "You are a reusable worker.\n\n**Do not narrate between tool calls.**\n";
    let text = prompt_text(
        "exec_1",
        None,
        LaunchPromptState::Recorded,
        Some(&launch),
        Some(body),
        false,
    );
    assert!(
        text.contains("  terse_worker_output_instructions: treatment, applied (in prompt body)\n"),
        "{text}"
    );
    assert!(text.contains("  legacy_exp: treatment, applied\n"), "{text}");
    assert!(!text.contains("launch options:"), "{text}");
    assert!(
        text.contains("Launch instructions: none (directives inlined in prompt body)\n"),
        "{text}"
    );
    let (_, prompt) = text.split_once("---\n").expect("separator");
    assert_eq!(prompt, body);
}

#[test]
fn prompt_view_reports_drawn_not_applied_pruned_missing_and_unknown_launch() {
    let launch = summary(
        arms(&[("delta_rereview", "treatment")]),
        &[("delta_rereview", Some("review_role"))],
    );
    let pruned = prompt_text("exec_1", None, LaunchPromptState::Pruned, Some(&launch), None, false);
    assert!(pruned.contains("Launch instructions: none\n"), "{pruned}");
    assert!(
        pruned.contains("treatment drawn, not applied: only applies to a specific review role; this run is not one"),
        "{pruned}"
    );
    assert!(pruned.contains("prompt body removed by retention"), "{pruned}");

    let missing = prompt_text("exec_2", None, LaunchPromptState::NotRecorded, None, None, false);
    assert!(missing.contains("no launch prompt was recorded"), "{missing}");

    let unknown_launch = prompt_text("exec_2", Some(99), LaunchPromptState::NotRecorded, None, None, false);
    assert_eq!(unknown_launch, "execution exec_2: has no recorded launch 99\n");
}

#[test]
fn prompt_json_is_the_stored_record() {
    let mut launch = summary(
        arms(&[("terse_worker_output", "treatment")]),
        &[("terse_worker_output", None)],
    );
    launch.applications.get_mut("terse_worker_output").unwrap().channel = Some("instructions".to_owned());
    launch.instruction_payload = Some("Keep it brief.".to_owned());
    launch.instruction_payloads = Some(vec![LaunchInstructionPayload {
        channel: "--append-system-prompt".to_owned(),
        payload: "Keep it brief.".to_owned(),
    }]);
    launch.experiment_directives = Some(vec![LaunchExperimentDirective {
        experiment: "terse_worker_output".to_owned(),
        version: Some("v1".to_owned()),
        directive: "Keep it brief.".to_owned(),
        channel: "--append-system-prompt".to_owned(),
    }]);
    launch.launch_options = Some(LaunchOptionsSummary {
        lean_environment: true,
        codex_background_terminal_timeout_ms: None,
        skip_prepush_checkleft_gate: false,
    });
    let text = prompt_text(
        "exec_1",
        None,
        LaunchPromptState::Recorded,
        Some(&launch),
        Some("hello"),
        true,
    );
    let value: serde_json::Value = serde_json::from_str(text.trim()).expect("json");
    assert_eq!(value["execution_id"], "exec_1");
    assert_eq!(value["state"], "recorded");
    assert_eq!(value["prompt"], "hello");
    assert_eq!(value["launch"]["applications"]["terse_worker_output"]["applied"], true);
    assert_eq!(
        value["launch"]["applications"]["terse_worker_output"]["channel"],
        "instructions"
    );
    assert_eq!(value["launch"]["instruction_payload"], "Keep it brief.");
    assert_eq!(
        value["launch"]["instruction_payloads"][0]["channel"],
        "--append-system-prompt"
    );
    assert_eq!(value["launch"]["instruction_payloads"][0]["payload"], "Keep it brief.");
    assert_eq!(
        value["launch"]["experiment_directives"][0]["experiment"],
        "terse_worker_output"
    );
    assert_eq!(value["launch"]["experiment_directives"][0]["version"], "v1");
    assert_eq!(value["launch"]["launch_options"]["lean_environment"], true);
}

#[test]
fn prompt_view_and_json_distinguish_empty_recorded_instructions_from_legacy_unrecorded_rows() {
    let empty_recorded = summary(arms(&[]), &[]);
    let text = prompt_text(
        "exec_new",
        None,
        LaunchPromptState::Recorded,
        Some(&empty_recorded),
        Some("hello"),
        false,
    );
    assert!(text.contains("Launch instructions: none\n"), "{text}");
    assert!(!text.contains("none recorded"), "{text}");

    let json_text = prompt_text(
        "exec_new",
        None,
        LaunchPromptState::Recorded,
        Some(&empty_recorded),
        Some("hello"),
        true,
    );
    let value: serde_json::Value = serde_json::from_str(json_text.trim()).expect("json");
    assert_eq!(value["launch"]["instruction_payloads"], serde_json::json!([]));
    assert_eq!(value["launch"]["experiment_directives"], serde_json::json!([]));

    let mut legacy = summary(arms(&[]), &[]);
    legacy.instruction_payloads = None;
    legacy.experiment_directives = None;
    let legacy_text = prompt_text(
        "exec_legacy",
        None,
        LaunchPromptState::Recorded,
        Some(&legacy),
        Some("hello"),
        false,
    );
    assert!(
        legacy_text.contains("Launch instructions: none recorded\n"),
        "{legacy_text}"
    );

    let legacy_json_text = prompt_text(
        "exec_legacy",
        None,
        LaunchPromptState::Recorded,
        Some(&legacy),
        Some("hello"),
        true,
    );
    let legacy_value: serde_json::Value = serde_json::from_str(legacy_json_text.trim()).expect("json");
    assert!(legacy_value["launch"].get("instruction_payloads").is_none());
    assert!(legacy_value["launch"].get("experiment_directives").is_none());
}
