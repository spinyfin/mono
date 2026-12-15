//! Launch-option and tool-guard experiment wiring tests for pane spawn.
use super::{record_tool_guard_application, resolve_tool_guard_experiments, worker_launch_options_in};
use crate::driver::LaunchOptions;
use crate::feature_flags::{
    BLOCKING_WAITS_EXPERIMENT, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
    EXPLORATION_SUBAGENT_EXPERIMENT, ExperimentArm, ExperimentArmSet, RANGED_READS_EXPERIMENT,
    TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
};
use crate::runner::worker_spawn::application;
use crate::work::TreatmentApplication;

fn arms_for(key: &str, arm: ExperimentArm) -> ExperimentArmSet {
    let mut set = ExperimentArmSet::new();
    set.insert(key, arm);
    set
}

#[test]
fn launch_options_keep_the_resolved_harness_when_active_entry_changes() {
    let _switch = crate::driver::test_support::bedrock_opencode_override(false);
    use crate::driver::test_support::{StubDriver, stub_descriptor};
    use crate::driver::{CapabilitySet, DriverRegistry};
    use std::sync::Arc;

    let registry = DriverRegistry::default();
    let launching = registry.require("bedrock").unwrap();
    let registry = registry.with_driver(
        "bedrock",
        Arc::new(StubDriver::new(
            crate::driver::DriverDescriptor {
                name: "bedrock",
                harness: "test-acp",
                ..stub_descriptor()
            },
            CapabilitySet::new([]),
        )),
    );
    let arms = arms_for(BLOCKING_WAITS_EXPERIMENT, ExperimentArm::Treatment);
    assert_eq!(
        worker_launch_options_in(launching.as_ref(), true, &arms).codex_background_terminal_timeout_ms,
        Some(crate::driver::CODEX_BLOCKING_WAITS_BACKGROUND_TERMINAL_TIMEOUT_MS),
    );
    assert_eq!(
        worker_launch_options_in(registry.require("bedrock").unwrap().as_ref(), true, &arms)
            .codex_background_terminal_timeout_ms,
        None,
    );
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
fn only_a_treated_claude_standard_worker_gets_the_exploration_subagent() {
    let treated = arms_for(EXPLORATION_SUBAGENT_EXPERIMENT, ExperimentArm::Treatment);
    assert!(worker_launch_options("claude", true, &treated).exploration_subagent);
    // Reviewers and other non-Standard workers are never treated.
    assert!(!worker_launch_options("claude", false, &treated).exploration_subagent);
    // Non-Claude drivers are never treated.
    for driver in ["codex", "grok", "agy", "agy-3p", "kiro", "bedrock"] {
        assert!(
            !worker_launch_options(driver, true, &treated).exploration_subagent,
            "{driver}"
        );
    }
    // Control, stopped, not_applicable, and absent arms are never treated.
    for arm in [
        ExperimentArm::Control,
        ExperimentArm::Stopped,
        ExperimentArm::NotApplicable,
    ] {
        assert!(
            !worker_launch_options("claude", true, &arms_for(EXPLORATION_SUBAGENT_EXPERIMENT, arm))
                .exploration_subagent,
            "{arm:?}"
        );
    }
    assert!(!worker_launch_options("claude", true, &ExperimentArmSet::new()).exploration_subagent);
}

#[test]
fn retired_terse_arms_never_select_a_directive_or_payload() {
    let registry = crate::driver::DriverRegistry::default();
    for slug in registry.slugs() {
        let driver = registry.require(slug).unwrap();
        for key in [
            crate::feature_flags::TERSE_WORKER_OUTPUT_EXPERIMENT,
            TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
        ] {
            for arm in [ExperimentArm::Treatment, ExperimentArm::Control, ExperimentArm::Stopped] {
                for standard in [true, false] {
                    let options = worker_launch_options_in(driver.as_ref(), standard, &arms_for(key, arm));
                    assert_eq!(
                        options,
                        worker_launch_options_in(driver.as_ref(), standard, &ExperimentArmSet::new())
                    );
                    // Even stale applied evidence must not select a new directive.
                    let applications = [(key.to_owned(), TreatmentApplication::applied(Some("instructions")))]
                        .into_iter()
                        .collect();
                    assert!(super::launch_experiment_directives(driver.as_ref(), &applications).is_empty());
                }
            }
        }
    }
}

#[test]
fn resolve_run_launch_wiring_drops_guard_and_sets_env_only_when_applied() {
    use super::render_env_directive;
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
fn ranged_read_guard_preserves_worker_and_driver_eligibility() {
    for (driver, standard, expected) in [
        ("claude", true, true),
        ("claude", false, false),
        ("codex", true, false),
        ("grok", true, false),
        ("agy", true, false),
    ] {
        let mut arms = ExperimentArmSet::new();
        arms.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
        let mut applications = application::initial(&arms);
        let options = resolve_tool_guard_experiments(LaunchOptions::default(), driver, &arms, standard);
        assert_eq!(options.ranged_reads, expected, "{driver}, standard={standard}");
        record_tool_guard_application(&mut applications, driver, standard, &options);
        let expected_application = if expected {
            TreatmentApplication::applied(Some("launch_option"))
        } else if driver == "claude" {
            TreatmentApplication::not_applied("worker_kind")
        } else {
            TreatmentApplication::not_applied("driver")
        };
        assert_eq!(applications[RANGED_READS_EXPERIMENT], expected_application);
    }
}

#[test]
fn historical_ci_watch_treatment_cannot_arm_a_launch_guard() {
    let arms = ExperimentArmSet::decode(r#"{"ci_watch_guard":"treatment"}"#).unwrap();
    let options = resolve_tool_guard_experiments(LaunchOptions::default(), "claude", &arms, true);
    assert_eq!(options, LaunchOptions::default());
    assert_eq!(arms.encode(), r#"{"ci_watch_guard":"treatment"}"#);
}

#[test]
fn ranged_read_guard_leaves_control_stopped_and_unrecorded_launches_unchanged() {
    for arm in [None, Some(ExperimentArm::Control), Some(ExperimentArm::Stopped)] {
        let mut arms = ExperimentArmSet::new();
        if let Some(arm) = arm {
            arms.insert(RANGED_READS_EXPERIMENT, arm);
        }
        let options = resolve_tool_guard_experiments(LaunchOptions::default(), "claude", &arms, true);
        assert_eq!(options, LaunchOptions::default());
    }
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
fn retired_instruction_treatment_is_absent_from_launch_lines_and_persisted_payloads() {
    use crate::driver::{AgyDriver, DriverRegistry, KiroDriver, SpawnRequest, agy::AgyQuotaGroup};
    use crate::runner::prompt::{ExecutionPromptParams, compose_execution_prompt};
    use crate::work::{
        CreateChoreInput, CreateExecutionInput, LaunchEvidenceInput, LaunchPrompt, StoredLaunchEvidence,
        TreatmentApplication, TreatmentApplications, WorkDb, WorkItem, test_support::create_product,
    };
    use boss_protocol::ExecutionKind;
    use std::sync::Arc;

    const ALL_CHANNELS: [&str; 3] = ["--append-system-prompt", "developer_instructions", "--rules"];

    let db = WorkDb::open(std::path::PathBuf::from(":memory:")).unwrap();
    let product_id = create_product(&db);
    let registry = DriverRegistry::default()
        .with_driver("agy-3p", Arc::new(AgyDriver::new(AgyQuotaGroup::ThirdParty)))
        .with_driver("kiro", Arc::new(KiroDriver::default()));
    let treated_arms = arms_for(TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT, ExperimentArm::Treatment);
    let control_arms = ExperimentArmSet::new();
    let directive = "**Do not narrate between tool calls.**";
    for (slug, model) in [
        ("claude", "sonnet"),
        ("codex", "gpt-5.6-terra"),
        ("grok", "grok-4"),
        ("agy", "gemini-4-neon"),
        ("agy-3p", "sonnet"),
        ("kiro", "claude-sonnet-4-5"),
    ] {
        let driver = registry.require(slug).unwrap();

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

            let options = worker_launch_options_in(driver.as_ref(), true, arms);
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
            let prompt = base_prompt;

            let mut applications = TreatmentApplications::new();
            if treated {
                let channel = Some("instructions");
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
                    .instruction_payloads(&[])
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

            assert!(persisted_payloads.is_empty(), "{slug}");
            assert!(persisted_directives.is_empty(), "{slug}");
            for ch in ALL_CHANNELS {
                assert_eq!(
                    extract_launch_channel_payload(&cmd, ch),
                    None,
                    "{slug}: unexpected channel {ch} in {cmd}"
                );
            }
            assert_eq!(persisted_prompt, prompt, "{slug}");
            assert!(!persisted_prompt.contains(directive), "{slug}");
        }
    }
}

// Slug-based fixture helpers resolve once, just as the production spawn does.
fn worker_launch_options(slug: &str, standard: bool, arms: &ExperimentArmSet) -> crate::driver::LaunchOptions {
    let driver = crate::driver::DriverRegistry::shared().require(slug).unwrap();
    worker_launch_options_in(driver.as_ref(), standard, arms)
}

fn resolve_run_launch_wiring(
    slug: &str,
    kind: &crate::worker_setup::WorkerKind,
    arms: Option<&str>,
    applications: &crate::work::TreatmentApplications,
    guard: Option<std::path::PathBuf>,
) -> super::RunLaunchWiring {
    let driver = crate::driver::DriverRegistry::shared().require(slug).unwrap();
    super::resolve_run_launch_wiring(driver.as_ref(), kind, arms, applications, guard)
}
