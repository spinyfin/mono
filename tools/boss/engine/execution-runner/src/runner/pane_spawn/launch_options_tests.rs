//! Launch-option and tool-guard experiment wiring tests for pane spawn.
use super::{
    record_tool_guard_application, runs_ci_remediation_brief, with_tool_guard_experiments, worker_launch_options,
    worker_launch_options_in,
};
use crate::driver::LaunchOptions;
use crate::feature_flags::{
    BLOCKING_WAITS_EXPERIMENT, CI_AS_BUILD_EXPERIMENT, CI_WATCH_GUARD_EXPERIMENT, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
    ExperimentArm, ExperimentArmSet, RANGED_READS_EXPERIMENT, TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
};
use crate::runner::worker_spawn::application;
use crate::work::{TreatmentApplication, TreatmentApplications};
use boss_protocol::ExecutionKind;

fn arms_for(key: &str, arm: ExperimentArm) -> ExperimentArmSet {
    let mut set = ExperimentArmSet::new();
    set.insert(key, arm);
    set
}

#[test]
fn launch_options_do_not_read_the_retired_autocompact_flag() {
    let empty = worker_launch_options("claude", true, &ExperimentArmSet::new());
    assert!(!empty.lean_environment);
    let with_stale_key = worker_launch_options("claude", true, &{
        let mut set = ExperimentArmSet::new();
        set.insert("worker_autocompact", ExperimentArm::Control);
        set
    });
    assert!(!with_stale_key.lean_environment);
}

#[test]
fn only_a_treated_claude_worker_gets_the_lean_environment() {
    let treated = worker_launch_options(
        "claude",
        true,
        &arms_for(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ExperimentArm::Treatment),
    );
    assert!(treated.lean_environment);
    for driver in ["grok", "codex", "agy"] {
        assert!(
            !worker_launch_options(
                driver,
                true,
                &arms_for(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ExperimentArm::Treatment)
            )
            .lean_environment,
            "{driver}"
        );
    }
    for arm in [ExperimentArm::Control, ExperimentArm::Stopped] {
        assert!(
            !worker_launch_options("claude", true, &arms_for(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, arm)).lean_environment,
            "{arm:?}"
        );
    }
    assert!(!worker_launch_options("claude", true, &ExperimentArmSet::new()).lean_environment);
}

#[test]
fn only_a_treated_codex_standard_worker_gets_the_background_terminal_timeout() {
    let treated_arms = arms_for(BLOCKING_WAITS_EXPERIMENT, ExperimentArm::Treatment);
    assert_eq!(
        worker_launch_options("codex", true, &treated_arms).codex_background_terminal_timeout_ms,
        Some(crate::driver::CODEX_BLOCKING_WAITS_BACKGROUND_TERMINAL_TIMEOUT_MS)
    );
    // Not a Standard worker, or not Codex: today's launch line.
    assert_eq!(
        worker_launch_options("codex", false, &treated_arms).codex_background_terminal_timeout_ms,
        None
    );
    for driver in ["claude", "grok", "agy"] {
        assert_eq!(
            worker_launch_options(driver, true, &treated_arms),
            if driver == "claude" {
                worker_launch_options("claude", true, &ExperimentArmSet::new())
            } else {
                Default::default()
            },
            "{driver}"
        );
    }
    for arm in [ExperimentArm::Control, ExperimentArm::Stopped] {
        assert_eq!(
            worker_launch_options("codex", true, &arms_for(BLOCKING_WAITS_EXPERIMENT, arm)),
            Default::default(),
            "{arm:?}"
        );
    }
    assert_eq!(
        worker_launch_options("codex", true, &ExperimentArmSet::new()),
        Default::default()
    );
}

#[test]
fn only_a_treated_standard_worker_with_an_instruction_channel_gets_the_directive() {
    let treated_arms = arms_for(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Treatment);
    for driver in ["claude", "codex", "grok"] {
        let options = worker_launch_options(driver, true, &treated_arms);
        assert_eq!(
            options.worker_output_directive,
            Some(crate::runner::prompt::TERSE_WORKER_OUTPUT_DIRECTIVE),
            "{driver}"
        );
        // Not a Standard worker: no directive anywhere.
        assert_eq!(
            worker_launch_options(driver, false, &treated_arms).worker_output_directive,
            None,
            "{driver} non-standard"
        );
        for arm in [ExperimentArm::Control, ExperimentArm::Stopped] {
            assert_eq!(
                worker_launch_options(
                    driver,
                    true,
                    &arms_for(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, arm)
                ),
                worker_launch_options(driver, true, &ExperimentArmSet::new()),
                "{driver} {arm:?}"
            );
        }
        assert_eq!(
            worker_launch_options(driver, true, &ExperimentArmSet::new()).worker_output_directive,
            None,
            "{driver} unrecorded"
        );
    }
    // Agy has no instruction channel, so its launch line never carries it.
    assert_eq!(worker_launch_options("agy", true, &treated_arms), Default::default());
    // Every registered driver whose harness is Antigravity (including a
    // synthetic second slug sharing that harness) has no instruction channel.
    let registry = crate::driver::DriverRegistry::default().with_driver(
        "agy-harness-alias",
        std::sync::Arc::new(crate::driver::test_support::AgyHarnessAliasDriver::new(
            "agy-harness-alias",
        )),
    );
    for slug in registry.slugs_for_harness(crate::driver::HARNESS_AGY) {
        assert_eq!(
            worker_launch_options_in(&registry, slug, true, &treated_arms),
            Default::default(),
            "{slug}"
        );
    }
    // A StubDriver with descriptor.harness == HARNESS_CLAUDE that does NOT
    // override instruction_channel() must agree across launch options,
    // payloads, channel classification, and experiment directives: all use
    // the prompt fallback so launch evidence cannot falsely claim a channel.
    let mut descriptor = crate::driver::test_support::stub_descriptor();
    descriptor.name = "claude-alias";
    descriptor.harness = crate::driver::HARNESS_CLAUDE;
    let registry = registry
        .with_driver(
            "claude-alias",
            std::sync::Arc::new(crate::driver::test_support::StubDriver::new(
                descriptor,
                crate::driver::CapabilitySet::new([]),
            )),
        )
        .with_driver(
            "claude-alias-driver",
            std::sync::Arc::new(crate::driver::claude::ClaudeDriver),
        );
    let stub_driver = registry.require("claude-alias").unwrap();
    let stub_options = worker_launch_options_in(&registry, "claude-alias", true, &treated_arms);
    assert_eq!(stub_options.worker_output_directive, None);
    assert!(stub_driver.launch_instruction_payloads(&stub_options).is_empty());
    let stub_channel = crate::runner::prompt::worker_output_channel_in(
        &registry,
        true,
        "claude-alias",
        &ExecutionKind::ChoreImplementation,
    );
    assert_eq!(stub_channel, Some(crate::effort::WORKER_OUTPUT_CHANNEL_PROMPT));
    let mut stub_apps = crate::work::TreatmentApplications::new();
    stub_apps.insert(
        TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.to_owned(),
        crate::work::TreatmentApplication::applied(stub_channel),
    );
    let stub_directives = super::launch_experiment_directives(stub_driver.as_ref(), &stub_apps);
    assert_eq!(stub_directives.len(), 1);
    assert_eq!(stub_directives[0].channel, crate::effort::WORKER_OUTPUT_CHANNEL_PROMPT);

    // A driver alias backed by ClaudeDriver (which overrides
    // instruction_channel()) agrees on "--append-system-prompt" everywhere.
    let alias_driver = registry.require("claude-alias-driver").unwrap();
    let alias_options = worker_launch_options_in(&registry, "claude-alias-driver", true, &treated_arms);
    assert_eq!(
        alias_options.worker_output_directive,
        Some(crate::runner::prompt::TERSE_WORKER_OUTPUT_DIRECTIVE)
    );
    let alias_payloads = alias_driver.launch_instruction_payloads(&alias_options);
    assert_eq!(alias_payloads.len(), 1);
    assert_eq!(alias_payloads[0].channel, "--append-system-prompt");
    let alias_channel = crate::runner::prompt::worker_output_channel_in(
        &registry,
        true,
        "claude-alias-driver",
        &ExecutionKind::ChoreImplementation,
    );
    assert_eq!(alias_channel, Some(crate::effort::WORKER_OUTPUT_CHANNEL_INSTRUCTIONS));
    let mut alias_apps = crate::work::TreatmentApplications::new();
    alias_apps.insert(
        TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.to_owned(),
        crate::work::TreatmentApplication::applied(alias_channel),
    );
    let alias_directives = super::launch_experiment_directives(alias_driver.as_ref(), &alias_apps);
    assert_eq!(alias_directives.len(), 1);
    assert_eq!(alias_directives[0].channel, "--append-system-prompt");
    // The retired prompt-placement key no longer treats anything.
    assert_eq!(
        worker_launch_options(
            "claude",
            true,
            &arms_for(
                crate::feature_flags::TERSE_WORKER_OUTPUT_EXPERIMENT,
                ExperimentArm::Treatment
            )
        ),
        Default::default()
    );
}

/// The directive text as each driver's launch line carries it, per driver
/// through its real argument builder: Claude `--append-system-prompt`,
/// Codex `-c developer_instructions=`, Grok `--rules`. Control, stopped and
/// unrecorded launches carry it nowhere, and an existing instruction
/// argument is appended to rather than replaced.
#[test]
fn launch_lines_carry_the_directive_in_the_instruction_channel_only_when_treated() {
    use crate::driver::{AgentDriver, SpawnRequest};

    let directive = crate::runner::prompt::TERSE_WORKER_OUTPUT_DIRECTIVE;
    let request = |model| SpawnRequest {
        model,
        effort: Some("high"),
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: Some("run-launch-line"),
    };
    let line = |driver: &str, arms: &ExperimentArmSet| -> String {
        let options = worker_launch_options(driver, true, arms);
        match driver {
            "claude" => {
                crate::driver::claude::ClaudeDriver
                    .spawn_invocation_with_options(request("sonnet"), &options)
                    .command
            }
            "codex" => {
                crate::driver::codex::CodexDriver::default()
                    .spawn_invocation_with_options(request("gpt-5.6-terra"), &options)
                    .command
            }
            "grok" => crate::driver::grok::build_grok_pane_command_with_options(
                &request("grok-4"),
                std::path::Path::new("/tmp/ws"),
                "session-1",
                &options,
            ),
            other => panic!("no launch-line builder for {other}"),
        }
    };
    let treated_arms = arms_for(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Treatment);
    for (driver, flag) in [
        ("claude", " --append-system-prompt "),
        ("codex", " -c 'developer_instructions="),
        ("grok", " --rules "),
    ] {
        let control = line(driver, &ExperimentArmSet::new());
        assert!(!control.contains("Do not narrate"), "{driver} control: {control}");
        assert!(!control.contains(flag.trim()), "{driver} control: {control}");
        for arm in [ExperimentArm::Control, ExperimentArm::Stopped] {
            assert_eq!(
                line(driver, &arms_for(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, arm)),
                control,
                "{driver} {arm:?}"
            );
        }
        let treated = line(driver, &treated_arms);
        assert!(treated.contains(flag), "{driver}: {treated}");
        assert!(
            treated.contains("Do not narrate between tool calls"),
            "{driver}: {treated}"
        );
        // Everything the control launch line carried is still there.
        assert!(
            treated.starts_with(control.trim_end_matches('\n')),
            "{driver} must append to, not replace, its launch line: {treated}"
        );
        if driver != "codex" {
            // Claude and Grok take the text verbatim as one quoted argument.
            assert!(treated.contains(&format!("'{directive}'")), "{driver}: {treated}");
        }
    }
}

#[test]
fn resolve_run_launch_wiring_drops_guard_and_sets_env_only_when_applied() {
    use super::{render_env_directive, resolve_run_launch_wiring};
    use crate::driver::{CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV, CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE, EnvDirective};
    use crate::work::{TreatmentApplication, TreatmentApplications};
    use crate::worker_setup::WorkerKind;
    use std::path::PathBuf;

    let key = crate::feature_flags::flags::ci_as_checkleft::KEY;
    let guard = Some(PathBuf::from("/tmp/settings/checkleft-guard.sh"));
    let treated_arms = arms_for(key, ExperimentArm::Treatment).encode();
    let control_arms = arms_for(key, ExperimentArm::Control).encode();
    let stopped_arms = arms_for(key, ExperimentArm::Stopped).encode();

    let applied: TreatmentApplications = [(
        key.to_owned(),
        TreatmentApplication::applied(Some("prompt_and_launch_option")),
    )]
    .into_iter()
    .collect();
    let control_apps: TreatmentApplications = [(key.to_owned(), TreatmentApplication::not_applied("control"))]
        .into_iter()
        .collect();
    let ineligible_apps: TreatmentApplications = [(
        key.to_owned(),
        TreatmentApplication::not_applied("worker_kind_or_repository"),
    )]
    .into_iter()
    .collect();

    // Treated runs across every driver (including non-Claude Codex/Grok/Agy)
    // drop the PreToolUse checkleft guard and export the exact opt-out token.
    for driver in ["claude", "codex", "grok", "agy"] {
        let wiring = resolve_run_launch_wiring(
            driver,
            &WorkerKind::Standard,
            Some(&treated_arms),
            &applied,
            guard.clone(),
        );
        assert!(
            wiring.launch_options.skip_prepush_checkleft_gate,
            "{driver}: treated run must set skip_prepush_checkleft_gate",
        );
        assert_eq!(
            wiring.checkleft_guard_script, None,
            "{driver}: treated run must drop checkleft_guard_script",
        );
        assert_eq!(
            wiring.checkleft_gate_env,
            EnvDirective::Set(
                CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV.to_owned(),
                CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE.to_owned(),
            ),
            "{driver}: treated run must export exact skip token",
        );
    }

    // Control, stopped, ineligible, unrecorded, and undecodable-arm runs
    // keep the PreToolUse guard and explicitly unset the skip env var.
    let empty_apps = TreatmentApplications::default();
    let non_treated_cases: Vec<(&str, Option<&str>, &TreatmentApplications)> = vec![
        ("control", Some(&control_arms), &control_apps),
        ("stopped", Some(&stopped_arms), &control_apps),
        ("ineligible", Some(&treated_arms), &ineligible_apps),
        ("unrecorded", None, &empty_apps),
        // Corrupt experiment_arms fails closed even if applications says Applied.
        ("undecodable", Some("{not-valid-json"), &applied),
    ];

    for (label, encoded_arms, apps) in &non_treated_cases {
        for driver in ["claude", "codex", "grok", "agy"] {
            let wiring = resolve_run_launch_wiring(driver, &WorkerKind::Standard, *encoded_arms, apps, guard.clone());
            assert!(
                !wiring.launch_options.skip_prepush_checkleft_gate,
                "{label}/{driver}: must fail closed",
            );
            assert_eq!(
                wiring.checkleft_guard_script, guard,
                "{label}/{driver}: must keep checkleft_guard_script",
            );
            assert_eq!(
                wiring.checkleft_gate_env,
                EnvDirective::Unset(CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV.to_owned()),
                "{label}/{driver}: must explicitly unset skip env var",
            );
        }
    }

    // Seed an inherited CUBE_SKIP_PREPUSH_CHECKLEFT_GATE=ci_as_checkleft
    // token (simulating a tmux server or shell profile leak) and verify the
    // rendered shell directive clears it for control, ineligible, and
    // undecodable launches while preserving it for treated launches.
    #[cfg(unix)]
    {
        use std::process::Command;

        for (label, encoded_arms, apps) in [
            ("control", Some(control_arms.as_str()), &control_apps),
            ("ineligible", Some(treated_arms.as_str()), &ineligible_apps),
            ("undecodable", Some("{not-valid-json"), &applied),
        ] {
            let wiring = resolve_run_launch_wiring("codex", &WorkerKind::Standard, encoded_arms, apps, guard.clone());
            let script = format!(
                "{}printf '%s' \"${{{}:-}}\"",
                render_env_directive(&wiring.checkleft_gate_env),
                CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV,
            );
            let out = Command::new("/bin/sh")
                .arg("-c")
                .arg(&script)
                .env(
                    CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV,
                    CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE,
                )
                .output()
                .unwrap();
            assert!(out.status.success(), "{label}: sh failed");
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "",
                "{label}: inherited token must be cleared by rendered unset directive",
            );
        }

        let treated_wiring = resolve_run_launch_wiring(
            "codex",
            &WorkerKind::Standard,
            Some(&treated_arms),
            &applied,
            guard.clone(),
        );
        let script = format!(
            "{}printf '%s' \"${{{}:-}}\"",
            render_env_directive(&treated_wiring.checkleft_gate_env),
            CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV,
        );
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(&script)
            .env_remove(CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV)
            .output()
            .unwrap();
        assert!(out.status.success(), "treated: sh failed");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE,
        );
    }
}

#[test]
fn ci_as_checkleft_wiring_reads_composition_decision_without_reprobing() {
    use super::resolve_run_launch_wiring;
    use crate::pr_template::PrTemplateSet;
    use crate::runner::prompt::{ExecutionPromptParams, compose_execution_prompt_with_evidence};
    use crate::runner::worker_spawn::application;
    use crate::work::WorkItem;
    use crate::worker_setup::worker_kind_for_execution;
    use boss_protocol::{ExecutionKind, ExecutionStatus, Task, TaskKind, TaskStatus, WorkExecution};
    use std::path::PathBuf;

    let key = crate::feature_flags::flags::ci_as_checkleft::KEY;
    let treated_set = arms_for(key, ExperimentArm::Treatment);
    let treated_encoded = treated_set.encode();
    let guard = Some(PathBuf::from("/tmp/settings/checkleft-guard.sh"));
    let templates = PrTemplateSet::default();

    let eligible_yaml = tempfile::tempdir().unwrap();
    std::fs::create_dir(eligible_yaml.path().join(".buildkite")).unwrap();
    std::fs::write(eligible_yaml.path().join("CHECKS.yaml"), "checks: []\n").unwrap();

    let no_checks = tempfile::tempdir().unwrap();
    std::fs::create_dir(no_checks.path().join(".buildkite")).unwrap();

    let task = Task::builder()
        .id("task_checkleft_wiring")
        .product_id("prod_1")
        .name("test")
        .description("test")
        .kind(TaskKind::Task)
        .status(TaskStatus::Active)
        .created_at("2026-01-01T00:00:00Z")
        .updated_at("2026-01-01T00:00:00Z")
        .build();
    let work_item = WorkItem::Task(task);
    let make_exec = |kind: ExecutionKind| {
        WorkExecution::builder()
            .id("exec_checkleft_wiring")
            .work_item_id("task_checkleft_wiring")
            .repo_remote_url("https://github.com/org/repo")
            .kind(kind)
            .status(ExecutionStatus::Running)
            .created_at("2026-01-01T00:00:00Z")
            .build()
    };

    // Eligible Standard run: composition records Applied; even if the
    // workspace markers are removed afterward, spawn wiring honours the
    // recorded decision so prompt and enforcement stay consistent.
    let exec = make_exec(ExecutionKind::TaskImplementation);
    let mut apps = application::initial(&treated_set);
    let _prompt = compose_execution_prompt_with_evidence(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&exec)
            .work_item(&work_item)
            .workspace_path(eligible_yaml.path())
            .pr_template_set(&templates)
            .ci_as_checkleft(true)
            .build(),
        &mut apps,
    );
    std::fs::remove_file(eligible_yaml.path().join("CHECKS.yaml")).unwrap();
    let wiring = resolve_run_launch_wiring(
        "codex",
        &worker_kind_for_execution(&exec.kind),
        Some(&treated_encoded),
        &apps,
        guard.clone(),
    );
    assert!(wiring.launch_options.skip_prepush_checkleft_gate);
    assert_eq!(wiring.checkleft_guard_script, None);

    // Ineligible workspace: composition records NotApplied; wiring fails closed.
    let mut ineligible_apps = application::initial(&treated_set);
    let _prompt = compose_execution_prompt_with_evidence(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&exec)
            .work_item(&work_item)
            .workspace_path(no_checks.path())
            .pr_template_set(&templates)
            .ci_as_checkleft(true)
            .build(),
        &mut ineligible_apps,
    );
    let wiring = resolve_run_launch_wiring(
        "codex",
        &worker_kind_for_execution(&exec.kind),
        Some(&treated_encoded),
        &ineligible_apps,
        guard.clone(),
    );
    assert!(!wiring.launch_options.skip_prepush_checkleft_gate);
    assert_eq!(wiring.checkleft_guard_script, guard);

    // Legacy CiRemediation: composition records NotApplied; wiring fails closed.
    let ci_rem = make_exec(ExecutionKind::CiRemediation);
    let mut ci_rem_apps = application::initial(&treated_set);
    let _prompt = compose_execution_prompt_with_evidence(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&ci_rem)
            .work_item(&work_item)
            .workspace_path(eligible_yaml.path())
            .pr_template_set(&templates)
            .ci_as_checkleft(true)
            .build(),
        &mut ci_rem_apps,
    );
    let wiring = resolve_run_launch_wiring(
        "codex",
        &worker_kind_for_execution(&ci_rem.kind),
        Some(&treated_encoded),
        &ci_rem_apps,
        guard.clone(),
    );
    assert!(!wiring.launch_options.skip_prepush_checkleft_gate);
    assert_eq!(wiring.checkleft_guard_script, guard);
}

#[test]
fn tool_guard_experiments_arm_only_a_treated_claude_standard_worker() {
    let treated_both = || {
        let mut set = ExperimentArmSet::new();
        set.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
        set.insert(CI_WATCH_GUARD_EXPERIMENT, ExperimentArm::Treatment);
        set
    };
    let armed = with_tool_guard_experiments(LaunchOptions::default(), "claude", &treated_both(), true, false);
    assert!(armed.ranged_reads && armed.ci_watch_guard);

    // Not a Standard worker (reviewer, triage, ...): never treated.
    let reviewer = with_tool_guard_experiments(LaunchOptions::default(), "claude", &treated_both(), false, false);
    assert!(!reviewer.ranged_reads && !reviewer.ci_watch_guard);

    // Other drivers have no settings-file PreToolUse to arm.
    for driver in ["grok", "codex", "agy"] {
        let other = with_tool_guard_experiments(LaunchOptions::default(), driver, &treated_both(), true, false);
        assert!(!other.ranged_reads && !other.ci_watch_guard, "{driver}");
    }

    // Control, stopped and unrecorded arms stay on today's launch.
    for arm in [ExperimentArm::Control, ExperimentArm::Stopped] {
        let mut set = ExperimentArmSet::new();
        set.insert(RANGED_READS_EXPERIMENT, arm);
        set.insert(CI_WATCH_GUARD_EXPERIMENT, arm);
        let options = with_tool_guard_experiments(LaunchOptions::default(), "claude", &set, true, false);
        assert!(!options.ranged_reads && !options.ci_watch_guard, "{arm:?}");
    }
    let none = with_tool_guard_experiments(
        LaunchOptions::default(),
        "claude",
        &ExperimentArmSet::new(),
        true,
        false,
    );
    assert!(!none.ranged_reads && !none.ci_watch_guard);
}

#[test]
fn each_tool_guard_experiment_is_armed_by_its_own_arm_only() {
    let mut only_reads = ExperimentArmSet::new();
    only_reads.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
    let options = with_tool_guard_experiments(LaunchOptions::default(), "claude", &only_reads, true, false);
    assert!(options.ranged_reads && !options.ci_watch_guard);

    let mut only_ci = ExperimentArmSet::new();
    only_ci.insert(CI_WATCH_GUARD_EXPERIMENT, ExperimentArm::Treatment);
    let options = with_tool_guard_experiments(LaunchOptions::default(), "claude", &only_ci, true, false);
    assert!(!options.ranged_reads && options.ci_watch_guard);
}

#[test]
fn ci_remediation_brief_is_exempt_from_the_ci_watch_guard_only() {
    let mut both = ExperimentArmSet::new();
    both.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
    both.insert(CI_WATCH_GUARD_EXPERIMENT, ExperimentArm::Treatment);
    let options = with_tool_guard_experiments(LaunchOptions::default(), "claude", &both, true, true);
    assert!(!options.ci_watch_guard, "the CI brief instructs `gh pr checks --watch`");
    assert!(options.ranged_reads, "the read gate has no quarrel with the CI brief");
}

fn treated_tool_guards() -> ExperimentArmSet {
    let mut set = ExperimentArmSet::new();
    set.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
    set.insert(CI_WATCH_GUARD_EXPERIMENT, ExperimentArm::Treatment);
    set
}

fn apply_guards(
    driver: &str,
    is_standard: bool,
    ci_remediation_brief: bool,
    applications: &mut TreatmentApplications,
) -> LaunchOptions {
    let options = super::resolve_tool_guard_experiments(
        LaunchOptions::default(),
        driver,
        &treated_tool_guards(),
        is_standard,
        ci_remediation_brief,
        applications,
    );
    record_tool_guard_application(applications, driver, is_standard, ci_remediation_brief, &options);
    options
}

#[test]
fn tool_guard_application_is_recorded_when_the_hooks_are_armed() {
    let mut applications = application::initial(&treated_tool_guards());
    let options = apply_guards("claude", true, false, &mut applications);
    assert!(options.ranged_reads && options.ci_watch_guard);
    assert_eq!(
        applications[RANGED_READS_EXPERIMENT],
        TreatmentApplication::applied(Some("launch_option"))
    );
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::applied(Some("launch_option"))
    );
}

#[test]
fn tool_guard_application_records_driver_when_the_launch_is_not_claude() {
    let mut applications = application::initial(&treated_tool_guards());
    let options = apply_guards("codex", true, false, &mut applications);
    assert!(!options.ranged_reads && !options.ci_watch_guard);
    assert_eq!(
        applications[RANGED_READS_EXPERIMENT],
        TreatmentApplication::not_applied("driver")
    );
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("driver")
    );
}

#[test]
fn tool_guard_application_records_worker_kind_when_the_worker_is_not_standard() {
    let mut applications = application::initial(&treated_tool_guards());
    let options = apply_guards("claude", false, false, &mut applications);
    assert!(!options.ranged_reads && !options.ci_watch_guard);
    assert_eq!(
        applications[RANGED_READS_EXPERIMENT],
        TreatmentApplication::not_applied("worker_kind")
    );
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("worker_kind")
    );
}

#[test]
fn tool_guard_application_records_ci_remediation_brief_only_for_the_ci_watch_guard() {
    let mut applications = application::initial(&treated_tool_guards());
    let options = apply_guards("claude", true, true, &mut applications);
    assert!(options.ranged_reads && !options.ci_watch_guard);
    assert_eq!(
        applications[RANGED_READS_EXPERIMENT],
        TreatmentApplication::applied(Some("launch_option"))
    );
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("ci_remediation_brief")
    );
}

#[test]
fn tool_guard_application_records_ci_as_build_exemption_from_the_recorded_decision() {
    let mut arms = treated_tool_guards();
    arms.insert(CI_AS_BUILD_EXPERIMENT, ExperimentArm::Treatment);
    let mut applications = application::initial(&arms);
    applications.insert(
        CI_AS_BUILD_EXPERIMENT.to_owned(),
        TreatmentApplication::applied(Some("prompt")),
    );
    let options = apply_guards("claude", true, false, &mut applications);
    assert!(options.ranged_reads && !options.ci_watch_guard);
    assert_eq!(
        applications[RANGED_READS_EXPERIMENT],
        TreatmentApplication::applied(Some("launch_option"))
    );
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("ci_as_build")
    );
}

#[test]
fn tool_guard_application_records_ci_as_checkleft_exemption_from_the_recorded_decision() {
    let key = crate::feature_flags::flags::ci_as_checkleft::KEY;
    let mut arms = treated_tool_guards();
    arms.insert(key, ExperimentArm::Treatment);
    let mut applications = application::initial(&arms);
    applications.insert(
        key.to_owned(),
        TreatmentApplication::applied(Some("prompt_and_launch_option")),
    );
    let options = apply_guards("claude", true, false, &mut applications);
    assert!(options.ranged_reads && !options.ci_watch_guard);
    assert_eq!(
        applications[RANGED_READS_EXPERIMENT],
        TreatmentApplication::applied(Some("launch_option"))
    );
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("ci_as_checkleft")
    );
}

#[test]
fn ci_as_build_exemption_is_keyed_on_composition_not_a_second_probe() {
    use crate::pr_template::PrTemplateSet;
    use crate::runner::prompt::{ExecutionPromptParams, compose_execution_prompt_with_evidence};
    use crate::work::WorkItem;
    use boss_protocol::{ExecutionStatus, Task, TaskKind, TaskStatus, WorkExecution};

    let mut treated = treated_tool_guards();
    treated.insert(CI_AS_BUILD_EXPERIMENT, ExperimentArm::Treatment);
    let eligible = tempfile::tempdir().unwrap();
    std::fs::write(eligible.path().join("MODULE.bazel"), "").unwrap();
    std::fs::create_dir(eligible.path().join(".buildkite")).unwrap();
    let task = Task::builder()
        .id("task_ci_watch_exemption")
        .product_id("prod_1")
        .name("test")
        .description("test")
        .kind(TaskKind::Task)
        .status(TaskStatus::Active)
        .created_at("2026-01-01T00:00:00Z")
        .updated_at("2026-01-01T00:00:00Z")
        .build();
    let exec = WorkExecution::builder()
        .id("exec_ci_watch_exemption")
        .work_item_id("task_ci_watch_exemption")
        .repo_remote_url("https://github.com/org/repo")
        .kind(ExecutionKind::TaskImplementation)
        .status(ExecutionStatus::Running)
        .created_at("2026-01-01T00:00:00Z")
        .build();
    let mut applications = application::initial(&treated);
    let _prompt = compose_execution_prompt_with_evidence(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&exec)
            .work_item(&WorkItem::Task(task))
            .workspace_path(eligible.path())
            .pr_template_set(&PrTemplateSet::default())
            .ci_as_build(true)
            .bazel_workspace(true)
            .build(),
        &mut applications,
    );
    assert_eq!(
        applications.get(CI_AS_BUILD_EXPERIMENT),
        Some(&TreatmentApplication::applied(Some("prompt")))
    );
    // Removing the Buildkite marker after composition must not re-arm the
    // guard: spawn reads the recorded decision, not the disk.
    std::fs::remove_dir(eligible.path().join(".buildkite")).unwrap();
    let options = apply_guards("claude", true, false, &mut applications);
    assert!(!options.ci_watch_guard);
    assert!(options.ranged_reads);
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("ci_as_build")
    );
}

#[test]
fn ci_as_checkleft_exemption_is_keyed_on_composition_not_a_second_probe() {
    use crate::pr_template::PrTemplateSet;
    use crate::runner::prompt::{ExecutionPromptParams, compose_execution_prompt_with_evidence};
    use crate::work::WorkItem;
    use boss_protocol::{ExecutionStatus, Task, TaskKind, TaskStatus, WorkExecution};

    let key = crate::feature_flags::flags::ci_as_checkleft::KEY;
    let mut treated = treated_tool_guards();
    treated.insert(key, ExperimentArm::Treatment);
    let eligible = tempfile::tempdir().unwrap();
    std::fs::create_dir(eligible.path().join(".buildkite")).unwrap();
    std::fs::write(eligible.path().join("CHECKS.yaml"), "checks: []\n").unwrap();
    let task = Task::builder()
        .id("task_ci_watch_checkleft_exemption")
        .product_id("prod_1")
        .name("test")
        .description("test")
        .kind(TaskKind::Task)
        .status(TaskStatus::Active)
        .created_at("2026-01-01T00:00:00Z")
        .updated_at("2026-01-01T00:00:00Z")
        .build();
    let exec = WorkExecution::builder()
        .id("exec_ci_watch_checkleft_exemption")
        .work_item_id("task_ci_watch_checkleft_exemption")
        .repo_remote_url("https://github.com/org/repo")
        .kind(ExecutionKind::TaskImplementation)
        .status(ExecutionStatus::Running)
        .created_at("2026-01-01T00:00:00Z")
        .build();
    let mut applications = application::initial(&treated);
    let _prompt = compose_execution_prompt_with_evidence(
        ExecutionPromptParams::builder()
            .review_signal_checks(|_| &[])
            .execution(&exec)
            .work_item(&WorkItem::Task(task))
            .workspace_path(eligible.path())
            .pr_template_set(&PrTemplateSet::default())
            .ci_as_checkleft(true)
            .build(),
        &mut applications,
    );
    assert_eq!(
        applications.get(key),
        Some(&TreatmentApplication::applied(Some("prompt_and_launch_option")))
    );
    std::fs::remove_file(eligible.path().join("CHECKS.yaml")).unwrap();
    let options = apply_guards("claude", true, false, &mut applications);
    assert!(!options.ci_watch_guard);
    assert_eq!(
        applications[CI_WATCH_GUARD_EXPERIMENT],
        TreatmentApplication::not_applied("ci_as_checkleft")
    );
}

#[test]
fn ci_remediation_brief_is_a_ci_remediation_execution_or_a_ci_fix_revision() {
    assert!(runs_ci_remediation_brief(&ExecutionKind::CiRemediation, None));
    assert!(runs_ci_remediation_brief(
        &ExecutionKind::RevisionImplementation,
        Some("ci-fix:crm_123")
    ));
    assert!(!runs_ci_remediation_brief(
        &ExecutionKind::RevisionImplementation,
        Some("merge-conflict:head")
    ));
    assert!(!runs_ci_remediation_brief(&ExecutionKind::RevisionImplementation, None));
    // A non-revision never runs the fragment, whatever its provenance says.
    assert!(!runs_ci_remediation_brief(
        &ExecutionKind::TaskImplementation,
        Some("ci-fix:crm_123")
    ));
    assert!(!runs_ci_remediation_brief(&ExecutionKind::ChoreImplementation, None));
}

/// Decode the exact payload carried on `command` for `channel`
/// (`--append-system-prompt`, `--rules`, or Codex's `-c developer_instructions=...`),
/// returning `None` when that channel does not appear in the launch args.
fn extract_launch_channel_payload(command: &str, channel: &str) -> Option<String> {
    let args = shlex::split(command).expect("launch command must be POSIX-quotable");
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if channel.starts_with("--") {
            if arg == channel {
                return iter.next().cloned();
            }
        } else if arg == "-c"
            && let Some(val) = iter.next()
            && let Some(raw_toml) = val.strip_prefix(&format!("{channel}="))
        {
            let decoded: String = serde_json::from_str(raw_toml)
                .unwrap_or_else(|err| panic!("failed to decode TOML basic string {raw_toml:?}: {err}"));
            return Some(decoded);
        }
    }
    None
}

#[test]
fn instruction_channel_payloads_match_driver_launch_line_for_every_driver() {
    use crate::driver::{AgyDriver, DriverRegistry, KiroDriver, SpawnRequest, agy::AgyQuotaGroup};
    use crate::runner::prompt::{
        ExecutionPromptParams, compose_execution_prompt, with_terse_worker_output_rule_in, worker_output_channel_in,
    };
    use crate::work::{
        CreateChoreInput, CreateExecutionInput, LaunchEvidenceInput, LaunchPrompt, StoredLaunchEvidence,
        TreatmentApplication, TreatmentApplications, WorkDb, WorkItem, test_support::create_product,
    };
    use boss_protocol::{ExecutionKind, LaunchExperimentDirective, LaunchInstructionPayload};
    use std::sync::Arc;

    const ALL_CHANNELS: [&str; 3] = ["--append-system-prompt", "developer_instructions", "--rules"];

    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let product_id = create_product(&db);
    let registry = DriverRegistry::default()
        .with_driver("agy-3p", Arc::new(AgyDriver::new(AgyQuotaGroup::ThirdParty)))
        .with_driver("kiro", Arc::new(KiroDriver::default()));
    let treated_arms = arms_for(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Treatment);
    let control_arms = ExperimentArmSet::new();
    let directive = crate::runner::prompt::TERSE_WORKER_OUTPUT_DIRECTIVE;
    let expected_version = format!(
        "v{}",
        crate::feature_flags::experiment_version(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT)
    );

    for (slug, model, expected_channel) in [
        ("claude", "sonnet", Some("--append-system-prompt")),
        ("codex", "gpt-5.6-terra", Some("developer_instructions")),
        ("grok", "grok-4", Some("--rules")),
        ("agy", "gemini-4-neon", None),
        ("agy-3p", "sonnet", None),
        ("kiro", "claude-sonnet-4-5", None),
    ] {
        let driver = registry.require(slug).unwrap();
        assert_eq!(driver.instruction_channel(), expected_channel, "{slug}");

        for (treated, arms) in [(true, &treated_arms), (false, &control_arms)] {
            let chore = db
                .create_chore(
                    CreateChoreInput::builder()
                        .product_id(&product_id)
                        .name(format!("{slug} treated={treated}"))
                        .driver(slug)
                        .build(),
                )
                .unwrap();
            let execution = db
                .create_execution(
                    CreateExecutionInput::builder()
                        .work_item_id(&chore.id)
                        .kind(ExecutionKind::ChoreImplementation)
                        .repo_remote_url("git@github.com:org/repo.git")
                        .cube_lease_id("lease-1")
                        .workspace_path("/tmp/ws")
                        .build(),
                )
                .unwrap();

            let options = worker_launch_options_in(&registry, slug, true, arms);
            let payloads = driver.launch_instruction_payloads(&options);
            let cmd = driver
                .spawn_invocation_with_options(
                    SpawnRequest {
                        model,
                        effort: Some("high"),
                        settings_path: None,
                        non_opus_auto_mode: false,
                        permission_mode_override: None,
                        run_id: Some("run-channel-test"),
                    },
                    &options,
                )
                .command;

            let work_item = WorkItem::Chore(chore);
            let base_prompt = compose_execution_prompt(
                ExecutionPromptParams::builder()
                    .review_signal_checks(|_| &[])
                    .execution(&execution)
                    .work_item(&work_item)
                    .workspace_path(std::path::Path::new("/tmp/ws"))
                    .pr_template_set(&crate::pr_template::PrTemplateSet::default())
                    .build(),
            );
            let prompt = with_terse_worker_output_rule_in(&registry, base_prompt, treated, slug, &execution.kind);

            let mut applications = TreatmentApplications::new();
            if treated {
                let channel = worker_output_channel_in(&registry, true, slug, &execution.kind);
                applications.insert(
                    TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.to_owned(),
                    TreatmentApplication::applied(channel),
                );
            }
            let directives = super::launch_experiment_directives(driver.as_ref(), &applications);

            let encoded_arms = (!arms.is_empty()).then(|| arms.encode());
            db.record_launch_evidence(
                &LaunchEvidenceInput::builder()
                    .execution_id(&execution.id)
                    .driver(slug)
                    .model(model)
                    .prompt(&prompt)
                    .maybe_arms(encoded_arms.as_deref())
                    .applications(&applications)
                    .transport("local")
                    .maybe_instruction_payload(payloads.first().map(|p| p.payload.as_str()))
                    .instruction_payloads(&payloads)
                    .experiment_directives(&directives)
                    .build(),
            )
            .unwrap();

            let StoredLaunchEvidence::Recorded(records) = db.launch_evidence(&execution.id, None, 1).unwrap() else {
                panic!("{slug}: missing launch evidence");
            };
            let LaunchPrompt::Text(persisted_prompt) = db
                .launch_prompt(&execution.id, records[0].launch_id, 1024 * 1024)
                .unwrap()
            else {
                panic!("{slug}: missing launch prompt");
            };
            let persisted_payloads = records[0]
                .instruction_payloads
                .as_deref()
                .expect("recorded instruction_payloads");
            let persisted_directives = records[0]
                .experiment_directives
                .as_deref()
                .expect("recorded experiment_directives");

            match (treated, expected_channel) {
                (true, Some(channel)) => {
                    assert_eq!(
                        persisted_payloads,
                        &[LaunchInstructionPayload {
                            channel: channel.to_owned(),
                            payload: directive.to_owned(),
                        }],
                        "{slug}"
                    );
                    let extracted = extract_launch_channel_payload(&cmd, &persisted_payloads[0].channel);
                    assert_eq!(
                        extracted.as_deref(),
                        Some(persisted_payloads[0].payload.as_str()),
                        "{slug}: decoded launch-line payload must equal persisted payload verbatim; cmd={cmd}"
                    );
                    assert_eq!(
                        persisted_directives,
                        &[LaunchExperimentDirective {
                            experiment: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.to_owned(),
                            version: Some(expected_version.clone()),
                            directive: directive.to_owned(),
                            channel: channel.to_owned(),
                        }],
                        "{slug}"
                    );
                    assert_eq!(persisted_prompt, prompt, "{slug}");
                    assert!(!persisted_prompt.contains(directive), "{slug}");
                }
                (true, None) => {
                    assert!(persisted_payloads.is_empty(), "{slug}");
                    for ch in ALL_CHANNELS {
                        assert_eq!(
                            extract_launch_channel_payload(&cmd, ch),
                            None,
                            "{slug}: unexpected launch channel {ch} in {cmd}"
                        );
                    }
                    assert_eq!(
                        persisted_directives,
                        &[LaunchExperimentDirective {
                            experiment: TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT.to_owned(),
                            version: Some(expected_version.clone()),
                            directive: directive.to_owned(),
                            channel: crate::effort::WORKER_OUTPUT_CHANNEL_PROMPT.to_owned(),
                        }],
                        "{slug}"
                    );
                    assert_eq!(persisted_prompt, prompt, "{slug}");
                    assert!(persisted_prompt.contains(directive), "{slug}");
                }
                (false, _) => {
                    assert!(persisted_payloads.is_empty(), "{slug}");
                    assert!(persisted_directives.is_empty(), "{slug}");
                    for ch in ALL_CHANNELS {
                        assert_eq!(
                            extract_launch_channel_payload(&cmd, ch),
                            None,
                            "{slug} untreated: unexpected launch channel {ch} in {cmd}"
                        );
                    }
                    assert_eq!(persisted_prompt, prompt, "{slug}");
                    assert!(!persisted_prompt.contains(directive), "{slug}");
                }
            }
        }
    }
}
