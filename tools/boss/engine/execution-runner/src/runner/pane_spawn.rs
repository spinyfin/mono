//! [`PaneSpawnRunner`]: the tmux worker [`ExecutionRunner`], plus the
//! boss-event shim install/resolve helpers it relies on.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration as StdDuration;

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;

use crate::host::{RunnerConfig, RunnerHost, RunnerHostFactory};
use crate::host::{StartWorkerInput, TmuxWorkerHost};
use crate::pane_summary;
use crate::work::{WorkDb, WorkExecution, WorkItem};
use boss_execution_contracts::slot_id_from_worker_id;
use boss_protocol::{ExecutionKind, ReviewBatchMemberRole, WorkItemBinding};

use super::prompt::structured_output_env_vars;
use super::spawn_confirmation::PromptSubmitPolicy;
use super::work_item::{work_item_created_via, work_item_id, work_item_name, work_item_task_kind};
use super::worker_spawn::{ComposedWorkerSpawn, WorkerSpawnOpts};
use sol_spawn::prepare_worker_spawn;

mod sol_spawn {
    //! Apply durable automatic Sol selection for eligible work at dispatch, after ordinary composition.
    use super::super::worker_spawn::{ComposedWorkerSpawn, WorkerSpawnOpts, compose_worker_spawn};
    use crate::effort::{ModelResolutionSource, SpawnConfig};
    use crate::work::{WorkDb, WorkExecution, WorkItem};
    use std::path::Path;

    pub(crate) async fn prepare_worker_spawn(
        db: &WorkDb,
        worker_id: &str,
        execution: &WorkExecution,
        work_item: &WorkItem,
        workspace_path: &Path,
        cube_change_id: Option<&str>,
        opts: WorkerSpawnOpts,
    ) -> anyhow::Result<ComposedWorkerSpawn> {
        let mut composed = compose_worker_spawn(
            db,
            worker_id,
            execution,
            work_item,
            workspace_path,
            cube_change_id,
            opts,
        )
        .await?;
        apply_sol_policy(db, execution, work_item, &mut composed.spawn_config)?;
        if composed.spawn_config.model == boss_engine_effort::sol::SOL_MODEL {
            crate::driver::codex::validate_sol_available().await?;
        }
        Ok(composed)
    }

    fn apply_sol_policy(
        db: &WorkDb,
        execution: &WorkExecution,
        work_item: &WorkItem,
        config: &mut SpawnConfig,
    ) -> anyhow::Result<()> {
        // Other drivers and explicitly chosen models never touch Sol state.
        let automatic_codex = config.driver == "codex"
            && !matches!(
                config.model_source,
                ModelResolutionSource::TaskOverride | ModelResolutionSource::PoolStrongTier
            );
        if !automatic_codex {
            return Ok(());
        }
        let eligible = match work_item {
            WorkItem::Task(task) | WorkItem::Chore(task) => boss_engine_effort::sol::eligible(
                task.effort_level,
                task.reasoning,
                Some(task.kind.clone()),
                &execution.kind,
                &task.created_via,
            ),
            _ => false,
        };
        if !eligible {
            return Ok(());
        }
        let selected = db.select_codex_sol_model(&execution.id, eligible, &config.model)?;
        // Only a Sol draw changes the launch; any other stored model is just the
        // base model recorded at an earlier compose, not a Sol selection.
        if selected == boss_engine_effort::sol::SOL_MODEL && selected != config.model {
            config.model = selected;
            config.model_source = ModelResolutionSource::SolExperiment;
        }
        tracing::info!(execution_id=%execution.id, model=%config.model, eligible,
        "resolved automatic worker model after automatic selection");
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::effort::{SpawnResolutionInput, resolve_spawn_config};
        use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};
        use boss_protocol::{EffortLevel, ReasoningMode};

        #[test]
        fn dispatch_applies_sol_only_to_eligible_codex_and_preserves_zero_percent() {
            for percentage in [0, 100] {
                for driver in ["codex", "claude", "grok"] {
                    let (_dir, db) = open_db();
                    db.set_codex_sol_percentage(percentage).unwrap();
                    let mut task = create_test_chore(&db, create_product(&db), "dispatch");
                    task.effort_level = Some(EffortLevel::Small);
                    task.reasoning = Some(ReasoningMode::Standard);
                    let execution = create_ready_chore_execution(&db, &task.id);
                    let mut config = resolve_spawn_config(
                        &SpawnResolutionInput::builder()
                            .task_driver(driver)
                            .effort_level(EffortLevel::Small)
                            .reasoning(ReasoningMode::Standard)
                            .build(),
                    )
                    .unwrap();
                    let original = config.model.clone();
                    apply_sol_policy(&db, &execution, &WorkItem::Chore(task), &mut config).unwrap();
                    assert_eq!(
                        config.model,
                        if driver == "codex" && percentage == 100 {
                            boss_engine_effort::sol::SOL_MODEL
                        } else {
                            &original
                        }
                    );
                }
            }
        }

        #[test]
        fn non_codex_and_explicit_model_dispatch_never_touch_sol_state() {
            let (_dir, db) = open_db();
            // A corrupt share would fail any Sol read.
            db.connect()
                .unwrap()
                .execute(
                    "INSERT INTO metadata(key,value) VALUES ('codex_sol_percentage','bogus')",
                    [],
                )
                .unwrap();
            let mut task = create_test_chore(&db, create_product(&db), "dispatch");
            task.effort_level = Some(EffortLevel::Small);
            task.reasoning = Some(ReasoningMode::Standard);
            let execution = create_ready_chore_execution(&db, &task.id);
            for driver in ["claude", "grok"] {
                let mut config = resolve_spawn_config(
                    &SpawnResolutionInput::builder()
                        .task_driver(driver)
                        .effort_level(EffortLevel::Small)
                        .reasoning(ReasoningMode::Standard)
                        .build(),
                )
                .unwrap();
                apply_sol_policy(&db, &execution, &WorkItem::Chore(task.clone()), &mut config).unwrap();
            }
            let mut config = resolve_spawn_config(
                &SpawnResolutionInput::builder()
                    .task_driver("codex")
                    .model_override("gpt-6-terra")
                    .effort_level(EffortLevel::Small)
                    .reasoning(ReasoningMode::Standard)
                    .build(),
            )
            .unwrap();
            apply_sol_policy(&db, &execution, &WorkItem::Chore(task), &mut config).unwrap();
            assert_eq!(config.model, "gpt-6-terra");
            let rows: i64 = db
                .connect()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM execution_sol_decisions", [], |r| r.get(0))
                .unwrap();
            assert_eq!(rows, 0);
        }
    }
}
use crate::{ExecutionRunner, RunOutcome, RunWaitState};

// The directive-to-shell rendering lives beside `EnvDirective` in the driver crate.
pub use boss_engine_driver::render_env_directive;

pub(crate) fn assemble_worker_command(
    priority: &str,
    worker_bin_dir: &Path,
    plan: &crate::driver::SpawnPlan,
) -> String {
    let env_prefix: String = plan.env.iter().map(render_env_directive).collect();
    let environment = boss_engine_worker_bin::environment::shell_environment_clause(worker_bin_dir);
    format!(
        "{priority}{}{}{env_prefix}{environment}{}",
        path_prepend_clause("BOSS_BIN_DIR"),
        path_prepend_clause(boss_engine_worker_bin::WORKER_BIN_DIR_ENV),
        plan.command,
    )
}

#[cfg(test)]
mod render_env_directive_tests {
    use super::render_env_directive;
    use crate::driver::EnvDirective;

    #[test]
    fn renders_unset() {
        assert_eq!(
            render_env_directive(&EnvDirective::Unset("ANTHROPIC_API_KEY".to_string())),
            "unset ANTHROPIC_API_KEY; "
        );
    }

    #[test]
    fn renders_set_with_plain_value() {
        assert_eq!(
            render_env_directive(&EnvDirective::Set("CODEX_HOME".to_string(), "/opt/codex".to_string())),
            "export CODEX_HOME='/opt/codex'; "
        );
    }

    #[test]
    fn renders_set_quoting_a_value_with_a_single_quote() {
        assert_eq!(
            render_env_directive(&EnvDirective::Set(
                "CODEX_HOME".to_string(),
                "/Users/a b/it's".to_string()
            )),
            "export CODEX_HOME='/Users/a b/it'\\''s'; "
        );
    }
}

#[cfg(test)]
mod apply_permission_extra_args_tests {
    use crate::driver::{AgentDriver, SpawnRequest};
    use crate::driver::{CodexDriver, WorkerKind, apply_permission_extra_args, codex::codex_sandbox_extra_args};

    #[test]
    fn empty_extra_args_leave_command_unchanged() {
        let cmd = "exec claude --model opus\n";
        assert_eq!(apply_permission_extra_args(cmd, &[]), cmd);
    }

    #[test]
    fn reviewer_has_no_os_sandbox() {
        let plan = CodexDriver::default().spawn_invocation(SpawnRequest {
            model: "gpt-5.6-terra",
            effort: None,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: Some("exec-review-1"),
        });
        let merged = apply_permission_extra_args(&plan.command, &codex_sandbox_extra_args(WorkerKind::Reviewer, false));
        assert!(
            !merged.contains("--sandbox"),
            "Reviewer must receive no OS sandbox: {merged}"
        );
        // Required contract flags survive the rewrite.
        assert!(merged.contains("--strict-config"), "{merged}");
        assert!(merged.contains("--no-alt-screen"), "{merged}");
        assert!(merged.contains("-a never"), "{merged}");
    }

    #[test]
    fn standard_sandbox_unenforced_adds_danger_full_access() {
        let plan = CodexDriver::default().spawn_invocation(SpawnRequest {
            model: "gpt-5.6-terra",
            effort: None,
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: Some("exec-standard-1"),
        });
        let merged = apply_permission_extra_args(&plan.command, &codex_sandbox_extra_args(WorkerKind::Standard, false));
        assert!(
            merged.contains("danger-full-access"),
            "Standard with codex_sandbox_enforced off must get --sandbox danger-full-access: {merged}"
        );
        assert!(
            !merged.contains("workspace-write"),
            "unexpected workspace-write sandbox: {merged}"
        );
        // Required contract flags survive the rewrite.
        assert!(merged.contains("--strict-config"), "{merged}");
        assert!(merged.contains("--no-alt-screen"), "{merged}");
        assert!(merged.contains("-a never"), "{merged}");
    }

    /// Grok spells its model flag `--model` (not ` -m `) and has no stdin
    /// redirect, so `apply_permission_extra_args`'s insertion-point search
    /// (before ` -m `, else before ` < `, else at the last `\n`) falls
    /// through to the newline fallback — the ONE branch no existing test of
    /// this function exercised (every prior test above is Codex-only, and
    /// Codex always hits the ` -m ` branch). Confirms the fallback lands the
    /// extras before the trailing newline (still the single typed pty line)
    /// rather than dropping or interleaving them.
    #[test]
    fn grok_extra_args_compose_via_the_newline_fallback_not_the_dash_m_branch() {
        use crate::driver::GrokDriver;
        use crate::driver::grok::{GROK_HOMES_ENV_TEST_LOCK, GROK_HOMES_ROOT_ENV, grok_home_for_run};

        // Stamp a disposable `$GROK_HOME` (session id + workspace-path
        // files) so `spawn_invocation` can build a real command without
        // running the network-touching `provision_workspace` — same shape
        // as `grok::tests::spawn_invocation_matches_execution_shape`,
        // reachable here only through `grok`'s public re-exports.
        let _lock = GROK_HOMES_ENV_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let prior_homes_env = std::env::var_os(GROK_HOMES_ROOT_ENV);
        let homes_root = tempfile::TempDir::new().unwrap();
        // SAFETY: serialised by `_lock`, held for this whole test.
        unsafe { std::env::set_var(GROK_HOMES_ROOT_ENV, homes_root.path()) };
        let run_id = "run-grok-extra-args-1";
        let grok_home = grok_home_for_run(run_id).unwrap();
        std::fs::create_dir_all(&grok_home).unwrap();
        std::fs::write(
            grok_home.join("boss-session-id"),
            "22222222-3333-4444-8555-666666666666\n",
        )
        .unwrap();
        std::fs::write(grok_home.join("boss-workspace-path"), "/tmp/ws-extra-args\n").unwrap();

        let plan = GrokDriver::default().spawn_invocation(SpawnRequest {
            model: "grok-4.6",
            effort: Some("high"),
            settings_path: None,
            non_opus_auto_mode: false,
            permission_mode_override: None,
            run_id: Some(run_id),
        });

        assert!(
            !plan.command.contains(" -m "),
            "grok spells its model flag --model, not -m: {}",
            plan.command
        );
        assert!(
            !plan.command.contains(" < "),
            "grok has no stdin redirect: {}",
            plan.command
        );
        assert_eq!(
            plan.command.matches('\n').count(),
            1,
            "must be a single typed line before extras are applied: {}",
            plan.command
        );

        let extra_args = vec![
            "--sandbox".to_owned(),
            "off".to_owned(),
            "--deny".to_owned(),
            "Bash(rm -rf *)".to_owned(),
        ];
        let merged = apply_permission_extra_args(&plan.command, &extra_args);

        // Every token — including flag names — comes back individually
        // shell-quoted (`boss_ssh_transport::shell_quote` applied per
        // element), not just values.
        assert!(merged.contains("'--sandbox' 'off'"), "{merged}");
        assert!(merged.contains("'--deny' 'Bash(rm -rf *)'"), "{merged}");
        assert_eq!(
            merged.matches('\n').count(),
            1,
            "extras must land on the single typed line, not add a second: {merged}"
        );
        assert!(
            merged.contains(".grok/initial-prompt.py"),
            "private input launcher must survive composition: {merged}"
        );
        // Newline-fallback: extras land right before the trailing '\n' —
        // after the other driver flags. The launcher forwards them verbatim.
        assert!(
            merged.trim_end().ends_with("'--deny' 'Bash(rm -rf *)'"),
            "extras must be appended after the rest of the command, not interleaved: {merged}"
        );

        // SAFETY: still serialised by `_lock`.
        match prior_homes_env {
            Some(v) => unsafe { std::env::set_var(GROK_HOMES_ROOT_ENV, v) },
            None => unsafe { std::env::remove_var(GROK_HOMES_ROOT_ENV) },
        }
    }
}

#[cfg(test)]
#[path = "pane_spawn/pty_initial_input_tests.rs"]
mod pty_initial_input_tests;

/// Launch knobs for this spawn: only a treated Claude worker gets the
/// lean environment, only a treated Codex Standard worker gets the longer
/// background-terminal timeout, and only a treated Standard worker on a driver
/// with an instruction channel (Claude, Codex, Grok) gets the terse output
/// directive there. Auto-compaction is unconditional on Claude's spawn line.
/// Other drivers, and control/stopped/unrecorded launches, stay on today's line.
fn worker_launch_options(
    driver: &str,
    standard_worker: bool,
    arms: &crate::feature_flags::ExperimentArmSet,
) -> crate::driver::LaunchOptions {
    worker_launch_options_in(crate::driver::DriverRegistry::shared(), driver, standard_worker, arms)
}

/// Per-run launch wiring derived once from the recorded `experiment_arms` and
/// composition-time `applications` decisions.
#[derive(Debug, PartialEq, Eq)]
struct RunLaunchWiring {
    launch_options: crate::driver::LaunchOptions,
    checkleft_guard_script: Option<PathBuf>,
    checkleft_gate_env: crate::driver::EnvDirective,
}

/// Build the per-run cube checkleft-gate env directive for `spawn_plan.env`.
///
/// Treated runs export the exact opt-out token after shell init so cube (and
/// any managed git `pre-push` hook) skips the local pre-push gate. Non-treated
/// runs (control, stopped, ineligible, undecodable) explicitly unset the
/// variable after shell init so an ambient token in the tmux server or user
/// shell profile cannot survive and disable the gate.
///
/// This is the sole env injection path for `CUBE_SKIP_PREPUSH_CHECKLEFT_GATE`:
/// cube and git hooks run as children of the worker agent launched by
/// `assemble_worker_command`, which renders `spawn_plan.env` right before
/// execing the agent.
fn checkleft_gate_env_directive(skip_prepush_checkleft_gate: bool) -> crate::driver::EnvDirective {
    if skip_prepush_checkleft_gate {
        crate::driver::EnvDirective::Set(
            crate::driver::CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV.to_owned(),
            crate::driver::CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE.to_owned(),
        )
    } else {
        crate::driver::EnvDirective::Unset(crate::driver::CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV.to_owned())
    }
}

/// Resolve per-run launch options, PreToolUse checkleft guard wiring, and the
/// checkleft-gate env directive from the recorded experiment arms and
/// composition-time treatment applications.
///
/// Reads `ci_as_checkleft`'s recorded decision from `applications` rather than
/// re-probing the workspace on disk, so prompt composition and spawn-time
/// enforcement gates can never diverge. Fails closed (logs a warning, keeps
/// the guard, unsets the env var) if `experiment_arms_encoded` fails to decode.
fn resolve_run_launch_wiring(
    driver: &str,
    worker_kind: &crate::worker_setup::WorkerKind,
    experiment_arms_encoded: Option<&str>,
    applications: &crate::work::TreatmentApplications,
    checkleft_guard_script: Option<PathBuf>,
) -> RunLaunchWiring {
    let (experiment_arms, arms_decoded_ok) = match experiment_arms_encoded {
        Some(text) => match crate::feature_flags::ExperimentArmSet::decode(text) {
            Ok(arms) => (arms, true),
            Err(error) => {
                tracing::warn!(
                    driver,
                    ?error,
                    "failed to decode experiment_arms for spawn; failing closed to default launch options",
                );
                (crate::feature_flags::ExperimentArmSet::default(), false)
            }
        },
        None => (crate::feature_flags::ExperimentArmSet::default(), true),
    };
    let standard_worker = matches!(worker_kind, crate::worker_setup::WorkerKind::Standard);
    let mut launch_options = worker_launch_options(driver, standard_worker, &experiment_arms);
    let skip_prepush_checkleft_gate = arms_decoded_ok && super::prompt::ci_as_checkleft::applied(applications);
    launch_options.skip_prepush_checkleft_gate = skip_prepush_checkleft_gate;
    let checkleft_guard_script = if skip_prepush_checkleft_gate {
        None
    } else {
        checkleft_guard_script
    };
    let checkleft_gate_env = checkleft_gate_env_directive(skip_prepush_checkleft_gate);
    RunLaunchWiring {
        launch_options,
        checkleft_guard_script,
        checkleft_gate_env,
    }
}

fn worker_launch_options_in(
    registry: &crate::driver::DriverRegistry,
    driver: &str,
    standard_worker: bool,
    arms: &crate::feature_flags::ExperimentArmSet,
) -> crate::driver::LaunchOptions {
    let is_claude = driver == "claude";
    crate::driver::LaunchOptions {
        lean_environment: is_claude && arms.is_treated(crate::feature_flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT),
        codex_background_terminal_timeout_ms: (driver == "codex"
            && standard_worker
            && arms.is_treated(crate::feature_flags::BLOCKING_WAITS_EXPERIMENT))
        .then_some(crate::driver::CODEX_BLOCKING_WAITS_BACKGROUND_TERMINAL_TIMEOUT_MS),
        worker_output_directive: (standard_worker
            && super::prompt::driver_has_worker_instruction_channel_in(registry, driver)
            && arms.is_treated(crate::feature_flags::TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT))
        .then_some(super::prompt::TERSE_WORKER_OUTPUT_DIRECTIVE),
        skip_prepush_checkleft_gate: false,
        ..crate::driver::LaunchOptions::default()
    }
}

/// Whether `execution_kind` / `created_via` run the CI-remediation brief: a
/// `ci_remediation` execution, or a revision created from a CI-fix attempt
/// (`created_via = "ci-fix:<id>"`). That brief tells the worker to wait on CI
/// with `gh pr checks --watch`, so the CI-watch guard must stay out of its way.
fn runs_ci_remediation_brief(execution_kind: &ExecutionKind, created_via: Option<&str>) -> bool {
    *execution_kind == ExecutionKind::CiRemediation
        || (*execution_kind == ExecutionKind::RevisionImplementation
            && created_via.is_some_and(|via| via.starts_with("ci-fix:")))
}

/// The tool-guard experiments, layered onto `options`. Only a treated Claude
/// Standard worker is armed: reviewers, triage and the other worker kinds are
/// never treated, and a CI-remediation brief is exempt from the CI-watch guard
/// (see [`runs_ci_remediation_brief`]). Other drivers have no PreToolUse
/// settings file to arm and stay on today's launch.
fn with_tool_guard_experiments(
    mut options: crate::driver::LaunchOptions,
    driver: &str,
    arms: &crate::feature_flags::ExperimentArmSet,
    is_standard_worker: bool,
    ci_remediation_brief: bool,
) -> crate::driver::LaunchOptions {
    let armed = driver == "claude" && is_standard_worker;
    options.ranged_reads = armed && arms.is_treated(crate::feature_flags::RANGED_READS_EXPERIMENT);
    options.ci_watch_guard =
        armed && !ci_remediation_brief && arms.is_treated(crate::feature_flags::CI_WATCH_GUARD_EXPERIMENT);
    options
}

#[cfg(test)]
mod launch_options_tests {
    use super::{
        runs_ci_remediation_brief, with_tool_guard_experiments, worker_launch_options, worker_launch_options_in,
    };
    use crate::driver::LaunchOptions;
    use crate::feature_flags::{
        BLOCKING_WAITS_EXPERIMENT, CI_WATCH_GUARD_EXPERIMENT, CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, ExperimentArm,
        ExperimentArmSet, RANGED_READS_EXPERIMENT, TERSE_WORKER_OUTPUT_INSTRUCTIONS_EXPERIMENT,
    };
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
                !worker_launch_options("claude", true, &arms_for(CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT, arm))
                    .lean_environment,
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
        let mut descriptor = crate::driver::test_support::stub_descriptor();
        descriptor.name = "claude-alias";
        descriptor.harness = crate::driver::HARNESS_CLAUDE;
        let registry = registry.with_driver(
            "claude-alias",
            std::sync::Arc::new(crate::driver::test_support::StubDriver::new(
                descriptor,
                crate::driver::CapabilitySet::new([]),
            )),
        );
        assert_eq!(
            worker_launch_options_in(&registry, "claude-alias", true, &treated_arms).worker_output_directive,
            Some(crate::runner::prompt::TERSE_WORKER_OUTPUT_DIRECTIVE)
        );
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
        use crate::driver::{
            CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV, CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE, EnvDirective,
        };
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
                let wiring =
                    resolve_run_launch_wiring(driver, &WorkerKind::Standard, *encoded_arms, apps, guard.clone());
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
                let wiring =
                    resolve_run_launch_wiring("codex", &WorkerKind::Standard, encoded_arms, apps, guard.clone());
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
}

/// `ExecutionRunner` that writes per-lease configuration, starts a detached
/// tmux worker, and registers its pid for hook-event correlation. The macOS
/// app may attach a viewer after the worker starts.
///
/// Returns `WorkerPaneAlive` once the pane is up **and** spawn
/// confirmation has seen driver-specific PTY evidence, the first
/// driver hook/session event, and evidence that the driver began a turn
/// on its prompt. The tmux session stays alive with its
/// agent working, and the workspace lease is retained until a
/// follow-up flow concludes the run. Real lifecycle (the pane signaling
/// "Stop" → run completes) lands once the events-socket consumer drives
/// state transitions.
pub struct PaneSpawnRunner {
    cfg: Arc<RunnerConfig>,
    /// Backing store for the pane-titlebar summary cache. Looked up
    /// in `run_execution` to compute a 2–4 word label for the work
    /// item before asking the app to spawn the pane.
    work_db: Arc<WorkDb>,
    /// Feature flags store — checked at spawn time to decide whether
    /// editorial controls are active for this execution.
    feature_flags: Arc<crate::feature_flags::FeatureFlagsStore>,
    /// Bound after construction. The engine adapter retains only a weak
    /// reference to its server, avoiding a runner/server ownership cycle.
    server_state: std::sync::OnceLock<Arc<dyn RunnerHostFactory>>,
    /// Test-injection override for the boss-event binary path. When set,
    /// `boss_event_binary()` returns this directly without consulting the
    /// environment — so tests don't depend on host PATH/filesystem layout.
    overrides: PaneSpawnOverrides,
}

#[derive(Default)]
struct PaneSpawnOverrides {
    boss_event_path: std::sync::OnceLock<PathBuf>,
    #[cfg(any(test, feature = "test-support"))]
    tmux_host: std::sync::OnceLock<TmuxWorkerHost>,
    /// When true, `run_execution` skips the composer-ready / turn-start
    /// wait. Existing pane-spawn tests inject a stub tmux that never
    /// paints driver chrome; they opt out via [`PaneSpawnRunner::set_skip_spawn_confirm`].
    #[cfg(any(test, feature = "test-support"))]
    skip_spawn_confirm: std::sync::atomic::AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    spawn_confirm_timeout: std::sync::OnceLock<StdDuration>,
}

impl PaneSpawnRunner {
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_tmux_host(&self, host: TmuxWorkerHost) {
        assert!(self.overrides.tmux_host.set(host).is_ok());
    }

    pub fn new(
        cfg: Arc<RunnerConfig>,
        work_db: Arc<WorkDb>,
        feature_flags: Arc<crate::feature_flags::FeatureFlagsStore>,
    ) -> Self {
        Self {
            cfg,
            work_db,
            feature_flags,
            server_state: std::sync::OnceLock::new(),
            overrides: PaneSpawnOverrides::default(),
        }
    }

    pub fn set_server_state(&self, server_state: Arc<dyn RunnerHostFactory>) {
        let _ = self.server_state.set(server_state);
    }

    /// Inject a known absolute boss-event path for tests so they don't
    /// depend on the host filesystem or `BOSS_EVENT_BIN` env var.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_boss_event_path(&self, path: PathBuf) {
        let _ = self.overrides.boss_event_path.set(path);
    }

    /// Skip the spawn-time composer/turn-start wait. Stub tmux in the
    /// existing pane-spawn tests never paints driver chrome.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_skip_spawn_confirm(&self, skip: bool) {
        self.overrides
            .skip_spawn_confirm
            .store(skip, std::sync::atomic::Ordering::SeqCst);
    }

    /// Override every confirmation wait (composer, turn-start, launcher
    /// delivery and each post-Return wait) with a short timeout so
    /// timeout-path tests do not sit on the production windows.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_spawn_confirm_timeout(&self, timeout: StdDuration) {
        let _ = self.overrides.spawn_confirm_timeout.set(timeout);
    }

    fn skip_spawn_confirm(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.overrides
                .skip_spawn_confirm
                .load(std::sync::atomic::Ordering::SeqCst)
        }
        #[cfg(not(any(test, feature = "test-support")))]
        {
            false
        }
    }

    fn spawn_confirm_timeouts(&self, driver: &dyn crate::driver::AgentDriver) -> (StdDuration, StdDuration) {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(timeout) = self.overrides.spawn_confirm_timeout.get() {
            return (*timeout, *timeout);
        }
        (
            super::spawn_confirmation::COMPOSER_READY_TIMEOUT,
            super::spawn_confirmation::turn_start_timeout_for_driver(driver, self.cfg.rollout_discovery_timeout),
        )
    }

    fn prompt_submit_policy(&self, driver: &dyn crate::driver::AgentDriver) -> PromptSubmitPolicy {
        let policy = PromptSubmitPolicy::for_driver(driver, self.cfg.rollout_discovery_timeout);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(timeout) = self.overrides.spawn_confirm_timeout.get() {
            return PromptSubmitPolicy {
                delivery_timeout: *timeout,
                confirm_timeout: *timeout,
                ..policy
            };
        }
        policy
    }

    fn events_socket_path(&self) -> PathBuf {
        self.cfg.events_socket_path.clone()
    }

    fn boss_event_binary(&self) -> PathBuf {
        if let Some(injected) = self.overrides.boss_event_path.get() {
            return injected.clone();
        }
        let engine_path = std::env::current_exe().unwrap_or_default();
        let workspace = std::env::var_os(boss_engine_worker_bin::BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
        let env_override = std::env::var_os("BOSS_EVENT_BIN").map(PathBuf::from);
        let boss_bin_dir = std::env::var_os(boss_engine_worker_bin::BOSS_BIN_DIR_ENV).map(PathBuf::from);
        let stable_bin_dir = boss_log_files::default_state_root().map(|root| root.join("bin"));
        resolve_boss_event_binary(
            &engine_path,
            workspace.as_deref(),
            env_override.as_deref(),
            boss_bin_dir.as_deref(),
            stable_bin_dir.as_deref(),
        )
        .unwrap_or_else(|| {
            panic!(
                "boss-event binary not found: none of BOSS_EVENT_BIN, BOSS_BIN_DIR, \
                 the stable bin dir, runfiles, bazel-bin, or the engine-sibling resolved \
                 to an existing file. A bare 'boss-event' in hook commands causes silent \
                 event-emission failures when the worker's sanitized PATH does not include it. \
                 Set BOSS_EVENT_BIN to the absolute boss-event path to fix this."
            )
        })
    }

    fn tmux_worker_host(&self, slot_id: u8, execution_id: &str) -> Result<TmuxWorkerHost> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(host) = self.overrides.tmux_host.get() {
            return Ok(host.clone());
        }
        let short_execution_id: String = execution_id
            .strip_prefix("exec_")
            .unwrap_or(execution_id)
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .take(12)
            .collect();
        if short_execution_id.is_empty() {
            anyhow::bail!("cannot derive tmux session name from empty execution id");
        }
        let session_name = format!("boss-{slot_id}-{short_execution_id}");
        let tmux = boss_tmux::Tmux::resolve(self.cfg.tmux_socket_path.clone())
            .with_context(|| format!("resolving tmux for execution {execution_id}"))?;
        let spawn_store: Arc<dyn crate::host::TmuxSpawnStore> = self.work_db.clone();
        Ok(TmuxWorkerHost::new(tmux, spawn_store, session_name))
    }
}

/// Resolve the absolute path of the `boss-event` shim. Thin re-export of
/// [`boss_engine_worker_bin::resolve_boss_event_binary`] so existing
/// `crate::resolve_boss_event_binary` call sites (and the
/// hard-panic contract in [`PaneSpawnRunner::boss_event_binary`]) stay
/// put. Shared with `resolve_boss_cli` via
/// [`boss_engine_worker_bin::resolve_engine_binary`].
pub fn resolve_boss_event_binary(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    env_override: Option<&Path>,
    boss_bin_dir: Option<&Path>,
    stable_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    boss_engine_worker_bin::resolve_boss_event_binary(
        engine_path,
        workspace_dir,
        env_override,
        boss_bin_dir,
        stable_bin_dir,
    )
}

/// One `PATH`-prepend clause for the worker's first shell line, e.g.
/// `[ -n "$BOSS_BIN_DIR" ] && export PATH="$BOSS_BIN_DIR:$PATH"; `.
///
/// The `[ -n … ]` guard makes an unset var a no-op, so the clause is
/// safe to emit unconditionally. Clauses compose left to right: the
/// *last* one emitted ends up first on `PATH`.
pub fn path_prepend_clause(var: &str) -> String {
    format!("[ -n \"${var}\" ] && export PATH=\"${var}:$PATH\"; ")
}

/// macOS tty canonical-mode line cap (`MAX_CANON`,
/// `/Library/Developer/CommandLineTools/SDKs/MacOSX.sdk/usr/include/sys/syslimits.h:89`).
/// Past this many bytes in one canonical-mode pty input line — content plus
/// its terminating newline — the kernel silently discards the ENTIRE line,
/// not just the overflow, while the tty still echoes the first `MAX_CANON`
/// bytes. The shell never receives a newline, so the typed command is never
/// run and the worker never starts. Confirmed by a local pty experiment: a
/// 1023-byte line + `\n` (1024 bytes total) is delivered whole; a 1024-byte
/// line + `\n` (1025 bytes total) delivers zero bytes.
const MAX_CANON_LINE_BYTES: usize = 1024;

/// Workspace-relative path of the script holding the full assembled pane
/// spawn command. Kept relative — never embedded as an absolute path in the
/// typed line — so the *typed* line's length never grows with the
/// workspace path. The tmux session's working directory is always the
/// workspace root, so a relative reference resolves correctly.
const INITIAL_INPUT_SCRIPT_REL_PATH: &str = ".boss/initial-input.sh";

/// Write the full assembled pane-spawn shell script (`PATH` prepends,
/// driver env directives, driver command) to
/// `<workspace_path>/.boss/initial-input.sh` and return the short,
/// fixed-length line to actually type into the pty.
///
/// Exists because pane spawn used to type the WHOLE assembled command
/// directly into the pty. On macOS the tty line discipline in canonical
/// mode silently drops any single input line over [`MAX_CANON_LINE_BYTES`]
/// bytes instead of truncating it, so a long enough driver/permission/
/// workspace-path/prompt combination meant the worker never started, with
/// no error surfaced anywhere. Sourcing a file keeps the typed line's
/// length independent of all of those — mirroring the remote-spawn path,
/// which already ships its initial input as a file for the same class of
/// reason (`ssh_spawn::RemoteSpawnPlan::initial_input_file`).
fn write_initial_input_script(workspace_path: &Path, script: &str) -> Result<String> {
    let script_path = workspace_path.join(INITIAL_INPUT_SCRIPT_REL_PATH);
    if let Some(parent) = script_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {} for the pane's initial-input script", parent.display()))?;
    }
    std::fs::write(&script_path, script)
        .with_context(|| format!("writing pane initial-input script to {}", script_path.display()))?;
    Ok(format!(". {INITIAL_INPUT_SCRIPT_REL_PATH}\n"))
}

/// Fail loudly rather than let a too-long canonical-mode pty line vanish
/// silently. `line` is what will actually be typed into the pane;
/// `driver_name` is named in the error so a `bossctl dispatch diagnose`-style
/// read immediately shows which driver tripped it.
///
/// This is a regression backstop, not the fix itself: after
/// [`write_initial_input_script`], `line` is a small fixed string regardless
/// of driver, permission-rule count, workspace path, or prompt size. But if
/// some future change reintroduces typing the full command (or otherwise
/// grows this line), this is what catches it at the very first spawn
/// attempt — as a loud dispatch failure — instead of a human noticing a
/// pane that silently never starts.
fn check_initial_input_length(line: &str, driver_name: &str) -> Result<()> {
    let len = line.len();
    if len > MAX_CANON_LINE_BYTES {
        return Err(anyhow!(
            "refusing to spawn {driver_name} worker: pane initial_input is {len} bytes, over the \
             macOS tty canonical-mode line cap of {MAX_CANON_LINE_BYTES} bytes (MAX_CANON); past \
             this length the kernel silently drops the ENTIRE typed line rather than just the \
             overflow, so the shell never receives a newline and the worker never starts"
        ));
    }
    Ok(())
}

use super::spawn_launch_limits::check_launch_command_arg_max;
#[cfg(test)]
pub(crate) use super::spawn_launch_limits::{check_arg_max_budget, local_arg_max};

/// Materialize the per-workspace launcher directory and return it, so the
/// caller can put it on the worker's `PATH`.
///
/// Keyed like [`crate::host::RunnerHost::worker_settings_path`]: under
/// `<settings_dir>/bin/<workspace-name>/`, so concurrent spawns for
/// different workspaces never rewrite each other's `boss` launcher.
/// The write itself is atomic (temp sibling + rename) via
/// [`boss_engine_worker_bin::write_boss_launcher`].
///
/// The directory always holds thin `boss` and `cube` launchers. Each `exec`s
/// the already-built CLI belonging to this engine, resolved by absolute path
/// via [`boss_engine_worker_bin::resolve_boss_cli`]. That resolver never
/// searches `PATH`; when it comes up empty the launcher is still written, and
/// running `boss` then fails immediately with a named diagnostic instead of
/// falling through to a repobin shim that spends ~30 seconds on `bazel build`
/// before reporting anything.
///
/// When the workspace root's `REPOBIN.toml` declares `checkleft` as a tool
/// or pin, the directory also holds a `checkleft` launcher that `exec`s the
/// engine-bundled repobin. Otherwise a leftover `checkleft` from a previous
/// spawn is removed. A sibling `<dir>.environment` directory (`bash-env`,
/// `.zshenv`) is written for [`boss_engine_worker_bin::environment::shell_environment_clause`].
///
/// `bossctl` is deliberately absent: this directory is prepended to the
/// worker's `PATH`, and the Boss-tier control surface stays Boss-tier.
///
/// Returns `None` if the directory or shell environment could not be written.
/// The caller aborts spawn rather than falling back to host tool resolution.
fn ensure_worker_bin_dir(settings_dir: &Path, workspace_path: &Path) -> Option<PathBuf> {
    let engine_path = std::env::current_exe().unwrap_or_default();
    ensure_worker_bin_dir_for_engine(settings_dir, workspace_path, &engine_path)
}

pub(crate) fn ensure_worker_bin_dir_for_engine(
    settings_dir: &Path,
    workspace_path: &Path,
    engine_path: &Path,
) -> Option<PathBuf> {
    let workspace_dir = std::env::var_os(boss_engine_worker_bin::BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let env_override = std::env::var_os(boss_engine_worker_bin::BOSS_CLI_BIN_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(boss_engine_worker_bin::BOSS_BIN_DIR_ENV).map(PathBuf::from);

    let resolved = boss_engine_worker_bin::resolve_boss_cli(
        engine_path,
        workspace_dir.as_deref(),
        env_override.as_deref(),
        boss_bin_dir.as_deref(),
    );
    if resolved.is_none() {
        tracing::warn!(
            "no already-built `boss` CLI found (checked BOSS_CLI_BIN, BOSS_BIN_DIR, engine \
             runfiles, bazel-bin, and the engine sibling). Workers will get a launcher that \
             fails loudly on `boss` rather than a build-from-source shim. Build it with \
             `bazel build --remote_download_outputs=toplevel //tools/boss/cli:boss` or set BOSS_CLI_BIN.",
        );
    }

    // Per-workspace subdirectory — same key as worker_settings_path — so
    // two concurrent spawns cannot truncate a shared `bin/boss`.
    let key = workspace_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "worker".to_owned());
    let dir = settings_dir.join(boss_engine_worker_bin::WORKER_BIN_SUBDIR).join(key);
    match boss_engine_worker_bin::write_boss_launcher(&dir, resolved.as_deref()) {
        Ok(launcher) => {
            tracing::debug!(
                launcher = %launcher.display(),
                target = %resolved.as_deref().map(|p| p.display().to_string()).unwrap_or_else(|| "<unresolved>".to_owned()),
                "worker `boss` launcher written",
            );
        }
        Err(err) => {
            tracing::error!(
                ?err,
                dir = %dir.display(),
                "could not write the worker `boss` launcher; aborting spawn",
            );
            return None;
        }
    }

    let cube_resolved = boss_engine_worker_bin::resolve_cube_cli_for_engine(engine_path);
    match boss_engine_worker_bin::write_cube_launcher(&dir, cube_resolved.as_deref()) {
        Ok(launcher) => {
            tracing::debug!(
                launcher = %launcher.display(),
                target = %cube_resolved
                    .as_deref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "<unresolved>".to_owned()),
                "worker `cube` launcher written",
            );
        }
        Err(err) => {
            // Unlike the `boss` arm, this directory may already hold a
            // `cube` file from a PREVIOUS worker in this workspace — a
            // derived-PR compose wrapper generated by an older engine.
            // A failed write means that stale wrapper was NOT cleared, so a bare
            // `cube` (or a `CUBE_BIN` pointed at this dir) could still
            // silently run the prior worker's compose logic. Fail closed
            // exactly like the `boss` arm: don't hand back a launcher dir
            // whose `cube` entry we can't vouch for.
            tracing::error!(
                ?err,
                dir = %dir.display(),
                "could not write the worker `cube` launcher; aborting spawn so a stale compose \
                 wrapper cannot remain on PATH",
            );
            return None;
        }
    }
    let repobin = boss_engine_worker_bin::resolve_engine_binary(
        "repobin",
        "tools/repobin/repobin",
        boss_engine_worker_bin::ResolvePaths {
            engine_path,
            workspace_dir: workspace_dir.as_deref(),
            env_override: None,
            boss_bin_dir: boss_bin_dir.as_deref(),
            stable_bin_dir: None,
        },
        false,
    );
    let host_path = std::env::var_os("PATH");
    let host_home = std::env::var_os("HOME").map(PathBuf::from);
    match boss_engine_worker_bin::environment::sync_checkleft_launcher(&dir, workspace_path, repobin.as_deref())
        .and_then(|_| {
            boss_engine_worker_bin::environment::sync_default_checkleft_launcher(
                &dir,
                workspace_path,
                repobin.as_deref(),
                host_path.as_deref(),
                host_home.as_deref(),
            )
        })
        .and_then(|_| boss_engine_worker_bin::environment::write_shell_environment(&dir))
    {
        Ok(_) => {
            if boss_engine_worker_bin::environment::workspace_declares_repo_tool(workspace_path, "checkleft") {
                tracing::debug!(
                    dir = %dir.display(),
                    "worker `checkleft` launcher written (the workspace's REPOBIN.toml declares checkleft)",
                );
            } else {
                tracing::debug!(
                    workspace = %workspace_path.display(),
                    "no `checkleft` launcher: the workspace's REPOBIN.toml does not declare checkleft",
                );
            }
        }
        Err(err) => {
            tracing::error!(
                ?err,
                "could not materialize the worker tool environment; aborting spawn"
            );
            return None;
        }
    }
    Some(dir)
}

/// Copy the boss-event shim binary to a stable location in the Boss
/// support directory. Called at engine startup so the path baked into
/// new worker settings.json files remains valid after a `bazel clean`.
///
/// `source_shim` is the currently-valid binary (from the runfiles tree
/// or bazel-bin). `stable_bin_dir` is the target directory
/// (`~/Library/Application Support/Boss/bin/`). Returns the stable path
/// on success. If `source_shim` is already inside `stable_bin_dir`,
/// returns `Ok(source_shim)` without copying (no-op for installed mode).
pub fn install_boss_event_to_stable_bin(source_shim: &Path, stable_bin_dir: &Path) -> io::Result<PathBuf> {
    let stable_path = stable_bin_dir.join("boss-event");
    if stable_path == source_shim {
        return Ok(stable_path);
    }
    std::fs::create_dir_all(stable_bin_dir)?;
    std::fs::copy(source_shim, &stable_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&stable_path)?.permissions();
        perms.set_mode(perms.mode() | 0o111);
        std::fs::set_permissions(&stable_path, perms)?;
    }
    Ok(stable_path)
}

#[async_trait]
impl ExecutionRunner for PaneSpawnRunner {
    async fn run_execution(
        &self,
        worker_id: &str,
        execution: &WorkExecution,
        work_item: &WorkItem,
        workspace_path: &Path,
        cube_change_id: Option<&str>,
    ) -> Result<RunOutcome> {
        // How long each step before the pane exists took. Reported with
        // "pane spawned for execution", so a slow spawn names its step.
        let spawn_began = std::time::Instant::now();
        let mut pre_pane = PrePaneTimings::default();
        let factory = self
            .server_state
            .get()
            .ok_or_else(|| anyhow!("PaneSpawnRunner not bound to ServerState"))?;
        let spawner = factory.bind()?;
        let guide_git_dir = if execution.kind == ExecutionKind::PrReviewGuide {
            let capture = self
                .work_db
                .get_pr_review_guide_comparison_by_id(&execution.work_item_id)?
                .context("review-guide comparison missing before spawn")?;
            match spawner.verify_review_guide(workspace_path, &capture.packet) {
                Ok(git_dir) => Some(git_dir),
                Err(error) => {
                    self.work_db.finish_pr_review_guide_attempt_for_terminal_execution(
                        &execution.id,
                        boss_protocol::ExecutionStatus::Failed,
                        &format!("{error:#}"),
                        true,
                    )?;
                    return Err(error);
                }
            }
        } else {
            None
        };

        // A kind that holds no cube lease (`progression`) runs in an
        // engine-owned scratch directory. Its empty internal lease id is
        // not exported as `BOSS_LEASE_ID` by the spawn flow; every other kind
        // must have been leased by the coordinator before the spawn.
        let lease_id = if execution.kind.holds_cube_lease() {
            execution
                .cube_lease_id
                .clone()
                .context("execution missing cube_lease_id; coordinator must lease before spawn")?
        } else {
            String::new()
        };

        // The coordinator already claimed a slot via WorkerPool —
        // `worker_id` is `worker-{N}` (main pool), `auto-worker-{N}`
        // (automation pool), or `review-{N}` (review pool); N is the slot
        // the engine owns. Decode it here and thread it into the spawn so
        // the app attaches its viewer to the slot the engine claimed.
        let slot_id = slot_id_from_worker_id(worker_id).ok_or_else(|| {
            anyhow!(
                "PaneSpawnRunner received worker_id {worker_id:?} that does not parse as worker-{{N}}, auto-worker-{{N}}, or review-{{N}}"
            )
        })?;

        // Compose the worker prompt and store it privately. The terminal
        // launcher reads the file and delivers it through the driver's stdin
        // after readiness, independently of the engine's lifetime.
        //
        // Prompt composition + effort/model resolution live in the
        // shared `compose_worker_spawn` so the SSH-remote adapter
        // (`SshHostAdapter::spawn_worker`) launches workers with a
        // byte-identical prompt; see that function for the per-execution
        // collaborator lookups (parent project, conflict / CI attempt,
        // crash-recovery branch, automation-triage preamble).
        let editorial_enabled = self.feature_flags.is_enabled("editorial_controls");
        // `worker_proposals` is the master kill switch for every proposal-backed
        // seam; `worker_signal_proposals_seam` is this seam's own flag. Both
        // must be on for the worker prompt to teach the `boss propose` verbs —
        // mirrors the read-path gate in
        // `completion::WorkerCompletionHandler::detect_and_file_worker_signals`
        // so the two halves of the migration move together.
        let worker_signal_proposals_seam_enabled = self.feature_flags.is_enabled("worker_proposals")
            && self.feature_flags.is_enabled("worker_signal_proposals_seam");
        // Mirrors `worker_signal_proposals_seam_enabled` above — see
        // `deferred_scope_directive`'s doc for why both halves of the
        // deferred-scope seam migration must move together.
        let deferred_scope_proposals_seam_enabled = self.feature_flags.is_enabled("worker_proposals")
            && self.feature_flags.is_enabled("deferred_scope_proposals_seam");
        // Mirrors `worker_signal_proposals_seam_enabled` above — see
        // `followups_emission_block`'s doc for why both halves of the
        // follow-ups seam migration must move together.
        let followup_proposals_seam_enabled = self.feature_flags.is_enabled("worker_proposals")
            && self.feature_flags.is_enabled("followup_proposals_seam");
        // Mirrors `worker_signal_proposals_seam_enabled` above — see
        // `WorkerSpawnOpts::automation_outcome_proposals_seam_enabled`'s doc:
        // this same value also gates the triage worker's CLAUDE.md via
        // `StartWorkerInput` below, so the preamble and CLAUDE.md never
        // disagree about which decision-declaration mechanism is live.
        let automation_outcome_proposals_seam_enabled = self.feature_flags.is_enabled("worker_proposals")
            && self.feature_flags.is_enabled("automation_outcome_proposals_seam");
        let review_batch_fanout_enabled = self.feature_flags.is_enabled("review_batch_fanout");
        // Mirrors `worker_signal_proposals_seam_enabled` above. This one is
        // the seam where the two halves moving together matters most: gating
        // the engine's completion path on a declaration the worker was never
        // taught to make would hold every run to the run-done backstop.
        let run_done_proposals_seam_enabled = self.feature_flags.is_enabled("worker_proposals")
            && self.feature_flags.is_enabled("run_done_proposals_seam");
        // Experiment arms are resolved inside `compose_worker_spawn` once the
        // launch driver is known, so driver-scoped experiments record
        // `not_applicable` for inapplicable launches and the brief, launch
        // options and launch record all come from one set.
        let compose_began = std::time::Instant::now();
        let ComposedWorkerSpawn {
            prompt_text,
            mut applications,
            evidence_arms,
            spawn_config,
            embedded_output_path: _,
        } = prepare_worker_spawn(
            &self.work_db,
            worker_id,
            execution,
            work_item,
            workspace_path,
            cube_change_id,
            WorkerSpawnOpts::builder()
                .review_signal_checks(self.cfg.review_signal_checks)
                .editorial_enabled(editorial_enabled)
                .max_embed_diff_lines(self.cfg.max_review_embed_diff_lines)
                .worker_signal_proposals_seam_enabled(worker_signal_proposals_seam_enabled)
                .deferred_scope_proposals_seam_enabled(deferred_scope_proposals_seam_enabled)
                .followup_proposals_seam_enabled(followup_proposals_seam_enabled)
                .automation_outcome_proposals_seam_enabled(automation_outcome_proposals_seam_enabled)
                .review_batch_fanout_enabled(review_batch_fanout_enabled)
                .run_done_proposals_seam_enabled(run_done_proposals_seam_enabled)
                .maybe_repo_guidance(spawner.repo_guidance())
                .feature_flags(self.feature_flags.clone())
                .build(),
        )
        .await
        // Every other fallible step below already names itself in its error
        // context; this one did not, so a composition failure surfaced to the
        // coordinator as a bare inner error with no indication that the SPAWN
        // is what aborted. That matters now that the coordinator logs this
        // error the instant the abort happens (`spawn aborted: …` /
        // `spawn_failed`): the chain it prints is the only account of which
        // step failed.
        .with_context(|| {
            format!(
                "composing the worker prompt and spawn config for execution {}",
                execution.id
            )
        })?;
        pre_pane.compose = compose_began.elapsed();

        // Resolve the driver once via the registry on the slug
        // `compose_worker_spawn` already validated. Every subsequent trait
        // call on this run (provision, spawn, settings wiring, live-state
        // capabilities) goes through this Arc — never a hardcoded concrete
        // driver type. A second registered driver therefore actually runs.
        let driver = crate::driver::DriverRegistry::default()
            .require(&spawn_config.driver)
            .map_err(|err| {
                anyhow!(
                    "spawn: resolving driver {:?} for execution {}: {err}",
                    spawn_config.driver,
                    execution.id,
                )
            })?;

        // Write the initial prompt (and gitignore + pre-trust) via the driver's
        // WorkspaceProvisioning capability. The driver's config_dir and
        // initial_prompt_filename (e.g. `.claude/initial-prompt.txt`) determine
        // the workspace reference the terminal launcher reads from.
        // Any opaque out-of-workspace runtime state the driver returns
        // (future Codex: Boss-owned CODEX_HOME / archive root) is persisted
        // on the execution so every teardown path can hand it back after
        // engine restart / orphan recovery / workspace release without
        // inferring a home from the engine environment.
        let provision_began = std::time::Instant::now();
        let runtime_state = boss_host_execution::input::provision(
            driver.as_ref(),
            workspace_path,
            prompt_text.as_bytes(),
            &execution.id,
            if execution.kind.holds_cube_lease() {
                crate::driver::ExecutionWorkspaceKind::Cube
            } else {
                crate::driver::ExecutionWorkspaceKind::Scratch
            },
        )
        .await
        .with_context(|| {
            format!(
                "provisioning workspace {} for execution {}",
                workspace_path.display(),
                execution.id,
            )
        })?;
        pre_pane.provision = provision_began.elapsed();
        // Persist must succeed when the driver returned state (Codex
        // CODEX_HOME): a silent failure would make every teardown path
        // no-op, leak Boss-owned homes, and skip auth adopt. Fail the
        // spawn so the caller can retry rather than leave an untracked home.
        // Claude returns None (no out-of-workspace state); clearing a stale
        // payload is best-effort and must not block spawn.
        match runtime_state.as_ref() {
            Some(state) => {
                self.work_db
                    .set_driver_runtime_state(&execution.id, Some(state))
                    .with_context(|| {
                        format!(
                            "persisting driver_runtime_state after provision for execution {} \
                             (driver={})",
                            execution.id,
                            driver.descriptor().name,
                        )
                    })?;
            }
            None => {
                if let Err(err) = self.work_db.set_driver_runtime_state(&execution.id, None) {
                    tracing::warn!(
                        execution_id = %execution.id,
                        driver = driver.descriptor().name,
                        error = %format!("{err:#}"),
                        "failed to clear driver_runtime_state after provision (non-fatal; no runtime state)",
                    );
                }
            }
        }

        // Structured-output artifacts (PR URL / review findings / triage
        // decision / followups): create the engine-owned scratch dir and clear
        // every stale file from a prior run of this exact execution id, then
        // hand the worker the absolute paths it may write. The same paths are
        // embedded in the worker prompt (see `compose_worker_spawn`); the
        // completion handler reads + validates them. Best-effort: a prepare
        // failure is non-fatal — the engine still falls back to the driver's
        // transcript-sentinel producer.
        let structured_output_dir = crate::structured_output::default_dir();
        let structured_output_env = match crate::structured_output::prepare_all(&structured_output_dir, &execution.id) {
            Ok(()) => structured_output_env_vars(&structured_output_dir, execution, work_item),
            Err(err) => {
                tracing::warn!(
                    execution_id = %execution.id,
                    dir = %structured_output_dir.display(),
                    ?err,
                    "spawn: could not prepare structured-output dir; worker will rely on \
                     the transcript-scrape fallback",
                );
                Vec::new()
            }
        };

        // The worker's session settings (boss-event hooks, deny rules)
        // live outside the workspace tree; point the agent at them with
        // `--settings` (or the driver-equivalent flag). `write_workspace_files`
        // writes the same path.
        let worker_settings_path = spawner.worker_settings_path(workspace_path);
        // Re-prepend BOSS_BIN_DIR to PATH in the worker's first shell line,
        // mirroring the Boss/coordinator pane (see BossPaneModel.swift and
        // the feba26d2 fix). `spawn_flow` already sets PATH with
        // BOSS_BIN_DIR ahead of a sanitized PATH in the pane *surface*
        // env, but the worker pane runs a login shell whose init scripts
        // (.zprofile, .zshrc) rebuild PATH from /etc/paths and the user's
        // dotfiles — which re-prepends `~/bin`, where a `repobin` shim of
        // `cube` / `boss` / `bossctl` typically lives. That shim is
        // independently versioned and has drifted from the bundled CLI
        // (e.g. it lacks `cube pr create`), so a worker that resolves the
        // shim instead of the bundled binary silently breaks. BOSS_BIN_DIR
        // itself survives init (init scripts don't unset custom env vars),
        // so we re-prepend it here: this line runs *after* init completes
        // and *before* the agent launches, so the agent — and every
        // tool-issued `cube`/`boss` subshell it spawns — inherits the
        // bundled-first PATH. The `[ -n "$BOSS_BIN_DIR" ]` guard is a no-op
        // in dev / bazel-run mode where BOSS_BIN_DIR is unset.
        // The answer agent is capability-restricted: force deny-by-default
        // `dontAsk` so its `permissions.allow` allowlist is authoritative and
        // cannot be downgraded to `auto` / `--dangerously-skip-permissions`
        // (which would bypass the settings rules). Every other kind keeps the
        // model-derived permission mode.
        //
        // Derive the worker kind ONCE and use it for BOTH the settings posture
        // (StartWorkerInput.worker_kind below) and the forced CLI mode, so the
        // two switches can never diverge — the exhaustive `WorkerKind` matches
        // force a new restricted kind to decide both.
        let worker_kind = crate::worker_setup::worker_kind_for_execution(&execution.kind);
        let permission_mode_override = worker_kind.forced_permission_mode();
        // Only a review-batch's Supervisor-role member gets the supervisor
        // CLAUDE.md, and only a PostMergeReviewer-role member gets the
        // post-merge one, instead of the leaf reviewer's; every other
        // `pr_review` execution (leaf members, and legacy memberless
        // reviewers) keeps the existing reviewer posture unchanged.
        let review_batch_member_role = if execution.kind == ExecutionKind::PrReview {
            self.work_db
                .review_batch_member_for_execution(&execution.id)
                .map_err(|error| {
                    anyhow::anyhow!(
                        "determining whether execution {} is a review supervisor: {error}",
                        execution.id
                    )
                })?
                .map(|member| member.role)
        } else {
            None
        };
        let is_review_supervisor = review_batch_member_role == Some(ReviewBatchMemberRole::Supervisor);
        let is_post_merge_reviewer = review_batch_member_role == Some(ReviewBatchMemberRole::PostMergeReviewer);
        // Any environment scrubbing/exporting a driver's spawn needs (e.g.
        // Claude unsetting ANTHROPIC_API_KEY so it authenticates via OAuth
        // credentials instead of a stray shell-profile key) is the driver's
        // own concern, carried on the `SpawnPlan.env` built here — the engine
        // renders those directives generically without knowing which driver
        // or which vars they name.
        // Materialise local guard scripts before permission config so Codex
        // can wire absolute paths into CODEX_HOME PreToolUse hooks.
        let crate::host::GuardScripts {
            settings_dir,
            path: path_guard_script,
            checkleft: checkleft_guard_script,
            git_store: git_store_guard_script,
        } = spawner.install_guard_scripts(&worker_kind, &execution.id)?;

        // Resolve per-run launch options, PreToolUse checkleft guard, and
        // checkleft-gate env directive from the recorded experiment arms and
        // composition-time treatment applications before wiring permission
        // hooks so treated `ci_as_checkleft` runs omit the PreToolUse
        // checkleft push guard for every driver and non-treated runs
        // explicitly unset the opt-out env var.
        let RunLaunchWiring {
            launch_options,
            checkleft_guard_script,
            checkleft_gate_env,
        } = resolve_run_launch_wiring(
            &spawn_config.driver,
            &worker_kind,
            spawn_config.experiment_arms.as_deref(),
            &applications,
            checkleft_guard_script,
        );

        // Permission artifacts (Codex: hooks + trust attest into CODEX_HOME;
        // Claude: empty — settings still come from worker_setup).
        let permission_input = crate::driver::PermissionInput {
            worker_kind: match worker_kind {
                crate::worker_setup::WorkerKind::Standard => crate::driver::WorkerKind::Standard,
                crate::worker_setup::WorkerKind::Reviewer => crate::driver::WorkerKind::Reviewer,
                crate::worker_setup::WorkerKind::Triage => crate::driver::WorkerKind::Triage,
                crate::worker_setup::WorkerKind::AnswerAgent => crate::driver::WorkerKind::AnswerAgent,
                crate::worker_setup::WorkerKind::ReviewGuide => crate::driver::WorkerKind::ReviewGuide,
                crate::worker_setup::WorkerKind::Progression => crate::driver::WorkerKind::Progression,
            },
            workspace_path: workspace_path.to_path_buf(),
            events_socket_path: self.events_socket_path(),
            frontend_socket_path: self.cfg.frontend_socket_path.clone(),
            boss_event_path: self.boss_event_binary(),
            run_id: execution.id.clone(),
            lease_id: lease_id.clone(),
            execution_kind: execution.kind.as_str().to_owned(),
            task_kind: work_item_task_kind(work_item).map(str::to_owned),
            is_remote: false,
            path_guard_script: path_guard_script.clone(),
            checkleft_guard_script: checkleft_guard_script.clone(),
            git_store_guard_script: git_store_guard_script.clone(),
            codex_sandbox_enforced: self.feature_flags.is_enabled("codex_sandbox_enforced"),
        };
        let permission_config_began = std::time::Instant::now();
        let permission_artifacts = driver
            .write_permission_config(&permission_input, &settings_dir)
            .await
            .with_context(|| {
                format!(
                    "writing permission/hook config for execution {} (driver={})",
                    execution.id,
                    driver.descriptor().name
                )
            })?;
        pre_pane.permission_config = permission_config_began.elapsed();

        let experiment_arms = spawn_config
            .experiment_arms
            .as_deref()
            .and_then(|text| crate::feature_flags::ExperimentArmSet::decode(text).ok())
            .unwrap_or_default();
        let slim_worker_brief = experiment_arms.is_treated(crate::feature_flags::SLIM_WORKER_BRIEF_EXPERIMENT);
        let launch_options = with_tool_guard_experiments(
            launch_options,
            &spawn_config.driver,
            &experiment_arms,
            matches!(worker_kind, crate::worker_setup::WorkerKind::Standard),
            runs_ci_remediation_brief(&execution.kind, work_item_created_via(work_item)),
        );
        super::worker_spawn::application::decision(
            &mut applications,
            crate::feature_flags::CLAUDE_LEAN_ENVIRONMENT_EXPERIMENT,
            launch_options.lean_environment,
            Some("launch_option"),
            "driver",
        );
        if spawn_config.driver != "claude" {
            super::worker_spawn::application::decision(
                &mut applications,
                crate::feature_flags::BLOCKING_WAITS_EXPERIMENT,
                launch_options.codex_background_terminal_timeout_ms.is_some(),
                Some("launch_option"),
                if matches!(worker_kind, crate::worker_setup::WorkerKind::Standard) {
                    "driver"
                } else {
                    "worker_kind"
                },
            );
        }
        let mut spawn_plan = driver.spawn_invocation_with_options(
            crate::driver::SpawnRequest {
                model: &spawn_config.model,
                effort: spawn_config.effort_value,
                settings_path: Some(&worker_settings_path),
                non_opus_auto_mode: spawner.non_opus_auto_mode(),
                permission_mode_override,
                run_id: Some(execution.id.as_str()),
            },
            &launch_options,
        );
        spawn_plan.env.push(checkleft_gate_env);
        // Merge permission-policy env (e.g. Codex CODEX_HOME) without
        // duplicating keys the spawn plan already set.
        for (key, value) in &permission_artifacts.env {
            if !spawn_plan
                .env
                .iter()
                .any(|d| matches!(d, crate::driver::EnvDirective::Set(k, _) if k == key))
            {
                spawn_plan
                    .env
                    .push(crate::driver::EnvDirective::Set(key.clone(), value.clone()));
            }
        }
        if let Some(git_dir) = guide_git_dir {
            use crate::driver::EnvDirective::{Set, Unset};
            if let Some((old_head, _)) = self.work_db.review_guide_update_context(&execution.id)? {
                spawner.verify_previous_head(workspace_path, &old_head)?;
                spawn_plan
                    .env
                    .push(Set("BOSS_REVIEW_GUIDE_PREVIOUS_HEAD_SHA".into(), old_head));
            } else {
                spawn_plan.env.push(Unset("BOSS_REVIEW_GUIDE_PREVIOUS_HEAD_SHA".into()));
            }
            let packet = self
                .work_db
                .get_pr_review_guide_comparison_by_id(&execution.work_item_id)?
                .context("review-guide comparison missing")?
                .packet;
            spawn_plan.env.extend([
                Set(
                    "BOSS_REVIEW_GUIDE_WORKSPACE".into(),
                    workspace_path.display().to_string(),
                ),
                Set("BOSS_REVIEW_GUIDE_HEAD_SHA".into(), packet.head_sha),
                Set("BOSS_REVIEW_GUIDE_BASE_SHA".into(), packet.merge_base_sha),
                // Name the pinned store explicitly: an ambient GIT_DIR makes
                // every bare git command a shared-store operation. The prompt
                // uses --git-dir for reads, and the store gate refuses writes.
                Set("BOSS_REVIEW_GUIDE_GIT_DIR".into(), git_dir.display().to_string()),
                Unset("GIT_DIR".into()),
                Set("GIT_PAGER".into(), "cat".into()),
                Set("RIPGREP_CONFIG_PATH".into(), "/dev/null".into()),
                Set("GIT_NO_LAZY_FETCH".into(), "1".into()),
                Set("GIT_TERMINAL_PROMPT".into(), "0".into()),
                Set("GIT_OPTIONAL_LOCKS".into(), "0".into()),
                Set("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
                Set("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
                Unset("GH_TOKEN".into()),
                Unset("GITHUB_TOKEN".into()),
                Unset("SSH_AUTH_SOCK".into()),
                Unset("GH_ENTERPRISE_TOKEN".into()),
                Unset("GITHUB_ENTERPRISE_TOKEN".into()),
                Unset("BOSS_ENGINE_CONTROL_TOKEN_PATH".into()),
            ]);
        }
        // Apply permission-policy CLI args after spawn_invocation so policy replaces any
        // driver default flags rather than being ignored.
        spawn_plan.command =
            crate::driver::apply_permission_extra_args(&spawn_plan.command, &permission_artifacts.extra_args);
        check_launch_command_arg_max(&spawn_plan.command, driver.descriptor().name)?;
        // The per-workspace launcher dir goes on *after* the BOSS_BIN_DIR
        // prepend so it ends up ahead of it. Its `boss` is pinned to an
        // absolute path, which is the only form that survives a login
        // shell rebuilding PATH; BOSS_BIN_DIR's own prepend is a bare
        // directory and is a no-op in dev mode, where the user's `~/bin`
        // repobin shim was winning.
        let worker_bin_dir = ensure_worker_bin_dir(&settings_dir, workspace_path)
            .context("materializing the worker tool environment")?;
        let priority_clause = spawner.throttle_clause(&self.work_db)?;
        let assembled_command = assemble_worker_command(priority_clause, &worker_bin_dir, &spawn_plan);
        // Write the full assembled command to a workspace-relative script and
        // type only a short, fixed-length line that sources it — never the
        // command itself. See `MAX_CANON_LINE_BYTES` for why: the pty's tty
        // line discipline in canonical mode silently drops an entire typed
        // line once it crosses macOS's MAX_CANON (1024 bytes), rather than
        // truncating it, so a long enough driver/permission/prompt
        // combination previously meant the worker never started at all —
        // with no error, just a pane that looked stuck mid-argument. This
        // mirrors the remote-spawn path, which already ships its initial
        // input as a file for the same class of reason (see
        // `ssh_spawn::RemoteSpawnPlan::initial_input_file`).
        let initial_input = write_initial_input_script(workspace_path, &assembled_command).with_context(|| {
            format!(
                "writing pane initial-input script for execution {} in workspace {}",
                execution.id,
                workspace_path.display(),
            )
        })?;
        // Hard backstop: `initial_input` above is now a small fixed string
        // regardless of driver, permission-rule count, workspace path, or
        // prompt size, so this should never trip. It stays in place so that
        // if some future change reintroduces typing the full command, the
        // very first spawn attempt fails loudly instead of silently vanishing
        // into a pane that never starts.
        check_initial_input_length(&initial_input, driver.descriptor().name)?;

        // Look up (or generate) a 2–4 word pane-titlebar summary for
        // this work item. The full run id is still used for logs and
        // every other identifier — this label is purely visual. The
        // engine supplies the utility-model provider at construction
        // (`RunnerConfig.utility`), and the helper handles every failure mode
        // (no credential, API error, cache miss) so a slow or unreachable
        // provider never blocks the spawn.
        let utility = self.cfg.utility.clone();
        let title_began = std::time::Instant::now();
        let title_summary = pane_summary::title_for_spawn(
            &self.work_db,
            utility.as_ref(),
            &execution.kind,
            review_batch_member_role.map(ReviewBatchMemberRole::stage),
            &execution.work_item_id,
            work_item,
        )
        .await;
        pre_pane.title = title_began.elapsed();

        let work_item_binding = Some(WorkItemBinding {
            work_item_id: work_item_id(work_item).to_owned(),
            work_item_name: work_item_name(work_item).to_owned(),
            execution_id: execution.id.clone(),
        });

        // Whether the coordinator's earlier `cube workspace goto --pr`
        // attempt for this `AnswerAgent` execution actually succeeded — see
        // `set_answer_agent_run_positioning` in `coordinator/execution.rs`.
        // `false` for every other worker kind (the field is ignored there).
        let checkout_positioned_on_pr_head = matches!(worker_kind, crate::worker_setup::WorkerKind::AnswerAgent)
            && self
                .work_db
                .get_answer_agent_run_by_execution(&execution.id)
                .ok()
                .flatten()
                .and_then(|run| run.workspace_positioned)
                .unwrap_or(false);

        // Attributed pool (not physical slot occupancy): automation that
        // spilled into Lower Decks still reports `"automation"`. Matches
        // `ExecutionCoordinator::attributed_pool_label`.
        let has_source_automation = matches!(
            self.work_db.source_automation_id_for_work_item(&execution.work_item_id),
            Ok(Some(_))
        );
        let pool = spawner.attributed_pool_label(execution, has_source_automation);
        let tmux_host = self
            .tmux_worker_host(slot_id, &execution.id)
            .context("local dispatch requires a tmux worker host")?;

        let recorded_launch_options = boss_protocol::LaunchOptionsSummary {
            lean_environment: launch_options.lean_environment,
            codex_background_terminal_timeout_ms: launch_options.codex_background_terminal_timeout_ms,
            skip_prepush_checkleft_gate: launch_options.skip_prepush_checkleft_gate,
        };
        self.work_db.record_launch_evidence(
            &crate::work::LaunchEvidenceInput::builder()
                .execution_id(&execution.id)
                .driver(&spawn_config.driver)
                .model(&spawn_config.model)
                .prompt(&prompt_text)
                .maybe_arms(evidence_arms.as_deref())
                .applications(&applications)
                .transport("local")
                .maybe_instruction_payload(launch_options.worker_output_directive)
                .maybe_launch_options((!recorded_launch_options.is_empty()).then_some(&recorded_launch_options))
                .build(),
        )?;
        self.work_db.begin_prompt_confirmation(&execution.id)?;
        let pane_start_began = std::time::Instant::now();
        let started = spawner
            .start_worker(
                StartWorkerInput::builder()
                    .run_id(execution.id.clone())
                    .lease_id(lease_id)
                    .slot_id(slot_id)
                    .workspace_path(workspace_path.to_path_buf())
                    .events_socket_path(self.events_socket_path())
                    .maybe_frontend_socket_path(self.cfg.frontend_socket_path.clone())
                    .maybe_control_token_path(if execution.kind == ExecutionKind::PrReviewGuide {
                        None
                    } else {
                        self.cfg.control_token_path.clone()
                    })
                    .boss_event_path(self.boss_event_binary())
                    .initial_input(initial_input)
                    .extra_env({
                        let mut env = structured_output_env;
                        env.push((
                            boss_engine_worker_bin::WORKER_BIN_DIR_ENV.to_owned(),
                            worker_bin_dir.display().to_string(),
                        ));
                        env
                    })
                    .maybe_title_summary(title_summary)
                    .task_title(work_item_name(work_item).to_owned())
                    .maybe_work_item_binding(work_item_binding)
                    .model(spawn_config.model.clone())
                    .draft_pr_mode(spawner.draft_pr_mode())
                    .execution_kind(execution.kind.as_str().to_owned())
                    .pool(pool.to_owned())
                    .live_metadata(spawner.live_metadata(execution, has_source_automation))
                    .maybe_task_kind(work_item_task_kind(work_item).map(str::to_owned))
                    // Per-kind worker posture (reviewer/triage/answer-agent are
                    // restricted; everything else is a Standard implementer),
                    // derived once above via the shared `worker_kind_for_execution`
                    // so the settings posture and the forced CLI permission mode
                    // are driven by one value and cannot diverge.
                    .worker_kind(worker_kind)
                    // Same Arc resolved above for provision/spawn — settings
                    // wiring and live-state capability flags use it too.
                    .driver(driver.clone())
                    .tmux_host(tmux_host.clone())
                    .automation_outcome_proposals_seam_enabled(automation_outcome_proposals_seam_enabled)
                    .run_done_proposals_seam_enabled(run_done_proposals_seam_enabled)
                    .worker_signal_proposals_seam_enabled(worker_signal_proposals_seam_enabled)
                    .is_review_supervisor(is_review_supervisor)
                    .is_post_merge_reviewer(is_post_merge_reviewer)
                    .checkout_positioned_on_pr_head(checkout_positioned_on_pr_head)
                    .launch_options(launch_options)
                    .slim_worker_brief(slim_worker_brief)
                    .build(),
                StdDuration::from_secs(30),
            )
            .await
            .with_context(|| format!("spawning worker pane for run {}", execution.id))?;
        pre_pane.pane_start = pane_start_began.elapsed();

        let start_timings = started.timings;
        let spawned_at = std::time::Instant::now();
        tracing::info!(
            worker_id,
            execution_id = %execution.id,
            slot_id = started.slot_id,
            shell_pid = started.shell_pid,
            effort_level = spawn_config
                .effort_level
                .map(|level| level.as_str())
                .unwrap_or("none"),
            effort_value = spawn_config.effort_value.unwrap_or("default"),
            model = %spawn_config.model,
            driver = driver.descriptor().name,
            compose_ms = pre_pane.compose.as_millis() as u64,
            provision_ms = pre_pane.provision.as_millis() as u64,
            permission_config_ms = pre_pane.permission_config.as_millis() as u64,
            title_ms = pre_pane.title.as_millis() as u64,
            pane_start_ms = pre_pane.pane_start.as_millis() as u64,
            workspace_files_ms = start_timings.workspace_files.as_millis() as u64,
            tmux_start_ms = start_timings.tmux_start.as_millis() as u64,
            viewer_attach_ms = start_timings.viewer_attach.as_millis() as u64,
            pre_pane_ms = spawn_began.elapsed().as_millis() as u64,
            "pane spawned for execution",
        );

        // Mid-spawn cancel reconciliation. A cancel / force-stop
        // can land while we were awaiting tmux worker creation and viewer
        // attachment: it marks the execution row `cancelled` but, with
        // no pid yet materialized, cannot reap the worker and
        // deliberately leaves the cube lease held (see
        // `WorkerCompletionHandler::force_release`). Now that the spawn
        // has returned — pid registered, slot mapped, live state stamped
        // — reap the just-spawned pane so it cannot outlive its
        // cancellation, and signal the coordinator to release the lease
        // the cancel path left for us. Without this the worker survives
        // unreaped in a workspace the engine believes is free.
        if let Some(cancelled) = self
            .take_cancelled_during_spawn(spawner.as_ref(), &execution.id, worker_id, &started, &spawn_config)
            .await
        {
            return Ok(cancelled);
        }

        if !self.skip_spawn_confirm() {
            // Attribute late-firing deadlines: everything between the pane
            // returning from `start_worker` and confirmation starting (the
            // cancel re-check above included) is logged so a deadline that
            // fires long after its nominal timeout can be pinned on this
            // gap or on the confirmation itself.
            tracing::info!(
                worker_id,
                execution_id = %execution.id,
                spawn_to_confirm_gap_ms = spawned_at.elapsed().as_millis() as u64,
                "starting spawn confirmation",
            );
            let (composer_timeout, turn_timeout) = self.spawn_confirm_timeouts(driver.as_ref());
            let confirm = confirm_local_spawn(
                &tmux_host,
                driver.as_ref(),
                spawner.driver_signals(),
                &self.work_db,
                &execution.id,
                workspace_path,
                SpawnConfirmBounds {
                    composer_timeout,
                    turn_timeout,
                    prompt: self.prompt_submit_policy(driver.as_ref()),
                },
            )
            .await;
            // A driver start that lands just after the start wait gave up
            // rescues the spawn from that failure only. Its brief still has to
            // be taken, so the prompt wait runs now, with its retries and its
            // own failure, instead of the veto reporting a live worker.
            let confirm = match confirm {
                Err(err)
                    if !err.is::<boss_tmux::BlockingDialogOnScreen>()
                        && late_start_rescues(spawner.driver_signals(), started.slot_id, &execution.id, &err) =>
                {
                    tracing::info!(
                        worker_id,
                        execution_id = %execution.id,
                        %err,
                        "driver started after the start wait expired; confirming prompt submission",
                    );
                    // The first confirmation can itself have run for minutes, so
                    // a cancel that landed during it must be noticed before the
                    // prompt wait can press Return and submit the brief.
                    if let Some(cancelled) = self
                        .take_cancelled_during_spawn(
                            spawner.as_ref(),
                            &execution.id,
                            worker_id,
                            &started,
                            &spawn_config,
                        )
                        .await
                    {
                        return Ok(cancelled);
                    }
                    confirm_prompt_after_late_start(
                        &tmux_host,
                        driver.as_ref(),
                        spawner.driver_signals(),
                        &execution.id,
                        workspace_path,
                        self.prompt_submit_policy(driver.as_ref()),
                        &self.work_db,
                    )
                    .await
                }
                other => other,
            };
            // Re-check cancellation once more after the late-start prompt
            // wait, which can itself run for minutes (it is also checked
            // before that wait starts).
            if let Some(cancelled) = self
                .take_cancelled_during_spawn(spawner.as_ref(), &execution.id, worker_id, &started, &spawn_config)
                .await
            {
                return Ok(cancelled);
            }
            if let Err(err) = confirm
                && (err.is::<boss_tmux::BlockingDialogOnScreen>()
                    || !reap_vetoed_by_late_evidence(spawner.driver_signals(), started.slot_id, &execution.id, &err))
            {
                tracing::warn!(
                    worker_id,
                    execution_id = %execution.id,
                    slot_id = started.slot_id,
                    %err,
                    "spawn confirmation failed; reaping the worker pane",
                );
                spawner.reap_worker_pane(&execution.id).await;
                return Err(err);
            }
        }

        // The pane is up and its agent is working, so the execution stays in
        // `running` — for every kind, not just `pr_review`. Nobody is waiting
        // for a human at this instant, and writing `waiting_human` here (the
        // pre-mono#2673 behaviour) put every worker's stored status in direct
        // contradiction with its own hook stream for the whole run.
        //
        // `waiting_human` now has exactly one writer — the worker-event
        // dispatcher, on the driver's awaiting-input signal — and is cleared
        // when the worker resumes. See `RunWaitState::WorkerPaneAlive` and
        // `tools/boss/docs/worker-liveness-contract.md`.
        self.work_db.finish_prompt_confirmation(&execution.id)?;
        let wait_state = RunWaitState::WorkerPaneAlive;
        let result_summary = format!(
            "Spawned tmux worker in slot {} (shell pid {}). Hook events from this run will surface on the engine events socket.",
            started.slot_id, started.shell_pid,
        );
        Ok(RunOutcome {
            wait_state,
            result_summary: Some(result_summary),
            attention: None,
            slot_id: Some(started.slot_id),
            spawn_config: Some(spawn_config),
        })
    }
}

impl PaneSpawnRunner {
    /// If the execution reached a terminal status while spawn/confirmation
    /// was in flight, reap the pane and return [`RunWaitState::CancelledDuringSpawn`].
    async fn take_cancelled_during_spawn(
        &self,
        spawner: &dyn RunnerHost,
        execution_id: &str,
        worker_id: &str,
        started: &crate::host::StartedWorker,
        spawn_config: &crate::effort::SpawnConfig,
    ) -> Option<RunOutcome> {
        match self.work_db.get_execution(execution_id) {
            Ok(exec) if exec.status.is_terminal() => {
                tracing::warn!(
                    worker_id,
                    execution_id,
                    status = %exec.status,
                    slot_id = started.slot_id,
                    shell_pid = started.shell_pid,
                    "spawn completed after the execution reached a terminal status mid-spawn; reaping the worker pane and releasing the deferred lease",
                );
                spawner.reap_worker_pane(execution_id).await;
                Some(RunOutcome {
                    wait_state: RunWaitState::CancelledDuringSpawn,
                    result_summary: Some(format!(
                        "Execution cancelled during spawn; reaped worker pane in slot {} (shell pid {}).",
                        started.slot_id, started.shell_pid,
                    )),
                    attention: None,
                    slot_id: None,
                    spawn_config: Some(spawn_config.clone()),
                })
            }
            Ok(_) => None,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    ?err,
                    "post-spawn cancel re-check failed; proceeding with normal completion",
                );
                None
            }
        }
    }
}

/// Whether evidence that arrived while confirmation was failing means the
/// worker must be kept. The check commits the reap atomically, so evidence
/// arriving after it cannot be recorded for a pane already being torn down.
///
/// A driver that never signalled is saved by any driver signal. One that
/// started but did not take its prompt has signalled already, so only a turn
/// saves it: without that distinction its `SessionStart` would veto the reap
/// and leave it idle and counted as live.
fn reap_vetoed_by_late_evidence(
    signals: Option<&dyn crate::host::DriverSignals>,
    slot_id: u8,
    run_id: &str,
    err: &anyhow::Error,
) -> bool {
    use super::spawn_confirmation::{SpawnConfirmationError, spawn_confirmation_error};
    let Some(signals) = signals else {
        return false;
    };
    if spawn_confirmation_error(err).is_some_and(SpawnConfirmationError::is_unsubmitted_prompt) {
        signals.commit_unsubmitted_reap(slot_id, run_id) == crate::host::UnsubmittedReap::PromptAccepted
    } else {
        signals.commit_never_started_reap(slot_id, run_id) == crate::host::NeverStartedReap::DriverSignalled
    }
}

/// Whether a driver start that arrived after the start wait failed rescues
/// the spawn from that failure. Commits the reap when no driver signal is
/// there, so a start arriving later cannot revive a pane being torn down.
fn late_start_rescues(
    signals: Option<&dyn crate::host::DriverSignals>,
    slot_id: u8,
    run_id: &str,
    err: &anyhow::Error,
) -> bool {
    use super::spawn_confirmation::{SpawnConfirmationError, spawn_confirmation_error};
    let Some(signals) = signals else {
        return false;
    };
    matches!(
        spawn_confirmation_error(err),
        Some(SpawnConfirmationError::ComposerNotReady { .. } | SpawnConfirmationError::TurnDidNotStart { .. })
    ) && signals.commit_never_started_reap(slot_id, run_id) == crate::host::NeverStartedReap::DriverSignalled
}

/// The prompt-acceptance wait for a driver whose start was only seen after
/// the start wait expired.
async fn confirm_prompt_after_late_start(
    tmux_host: &TmuxWorkerHost,
    driver: &dyn crate::driver::AgentDriver,
    signals: Option<&dyn crate::host::DriverSignals>,
    run_id: &str,
    workspace_path: &Path,
    prompt: PromptSubmitPolicy,
    work_db: &WorkDb,
) -> Result<()> {
    let Some(signals) = signals else {
        return Ok(());
    };
    let home = driver.delivery_home(workspace_path, run_id);
    let last_capture = std::sync::Mutex::new(String::new());
    let result = confirm_prompt_phase(
        tmux_host,
        driver.descriptor().name,
        signals,
        run_id,
        &home,
        prompt,
        PromptPhaseContext {
            last_capture: &last_capture,
            work_db,
        },
    )
    .await;
    log_delivery_steps(run_id, driver.descriptor().name, &home);
    let result = with_launcher_diagnostics(result, &home);
    if result.is_err() {
        tracing::warn!(run_id, last_pane_text = %last_capture.lock().expect("capture mutex poisoned"),
            "spawn confirmation evidence at failure");
    }
    result
}

/// Wait for the driver to take its prompt, re-sending Return (never the
/// paste) a bounded number of times. The pane's text is kept in `last_capture`
/// on failure as the best account of why.
struct PromptPhaseContext<'a> {
    last_capture: &'a std::sync::Mutex<String>,
    work_db: &'a WorkDb,
}

async fn confirm_prompt_phase(
    tmux_host: &TmuxWorkerHost,
    driver_name: &str,
    signals: &dyn crate::host::DriverSignals,
    run_id: &str,
    home: &Path,
    prompt: PromptSubmitPolicy,
    context: PromptPhaseContext<'_>,
) -> Result<()> {
    let PromptPhaseContext { last_capture, work_db } = context;
    let result = super::spawn_confirmation::confirm_prompt_submitted(
        driver_name,
        run_id,
        prompt,
        || async { signals.has_prompt_accepted_for_run(run_id) },
        || async { crate::driver::initial_prompt::delivery_state(home) },
        // Return alone: the launcher pasted the brief, and it is never pasted again.
        || async {
            let driver = crate::driver::DriverRegistry::default().require(driver_name)?;
            tmux_host
                .tmux()
                .clone()
                .with_blocking_dialog_markers(driver.blocking_dialog_markers())
                .send_submit(tmux_host.session_name())
                .await
        },
        || {
            work_db
                .get_execution(run_id)
                .is_ok_and(|exec| exec.status.is_terminal())
        },
    )
    .await;
    // A stalled capture must not hold up the reap.
    if result.is_err()
        && !work_db
            .get_execution(run_id)
            .is_ok_and(|exec| exec.status.is_terminal())
        && let Ok(Ok(visible)) = tokio::time::timeout(
            prompt.confirm_timeout,
            tmux_host.tmux().capture_pane(tmux_host.session_name()),
        )
        .await
    {
        store_capture_snapshot(last_capture, &visible);
    }
    if let Some(marker) = crate::driver::initial_prompt::blocking_dialog_marker(home) {
        return Err(boss_tmux::BlockingDialogOnScreen { marker }.into());
    }
    result
}

/// Wall-clock time of each step a local spawn takes before its pane exists.
///
/// `provision` is the driver's own preparation and is where drivers differ:
/// Claude and Codex write files, while Grok also runs its posture and
/// capability checks as subprocesses. Whatever `pre_pane_ms` holds beyond
/// these five is the work between them (database reads, guard scripts, the
/// launcher script).
#[derive(Default)]
struct PrePaneTimings {
    /// Composing the prompt and resolving the model, effort and driver.
    compose: StdDuration,
    /// The driver's `provision_workspace`.
    provision: StdDuration,
    /// The driver's `write_permission_config`.
    permission_config: StdDuration,
    /// The pane title, which can ask the utility model for a summary.
    title: StdDuration,
    /// The whole `start_worker` call: workspace file and settings writes, tmux start and the
    /// app viewer attach. The three parts are in `start_worker`'s `StartWorkerTimings`.
    pane_start: StdDuration,
}

/// The bounds on each of spawn confirmation's waits.
pub(crate) struct SpawnConfirmBounds {
    pub(crate) composer_timeout: StdDuration,
    pub(crate) turn_timeout: StdDuration,
    pub(crate) prompt: PromptSubmitPolicy,
}

/// Report the launcher's delivery steps: readiness and how long it took, the
/// paste, what showed the composer had taken it, and Return. The pane is the
/// driver's terminal, so the launcher records them in a file instead.
fn log_delivery_steps(run_id: &str, driver_name: &str, home: &Path) {
    for step in crate::driver::initial_prompt::read_delivery_log(home) {
        let detail = serde_json::Value::Object(step.fields);
        let (message, degraded) = match step.step.as_str() {
            "ready" => ("prompt delivery: composer ready", false),
            "paste_sent" => ("prompt delivery: paste sent", false),
            "paste_landed" => ("prompt delivery: composer showed the pasted brief", false),
            "paste_unverified" => (
                "prompt delivery: composer never showed the pasted brief; Return sent without that evidence",
                true,
            ),
            "submit_sent" => ("prompt delivery: submit sent", false),
            "failed" => ("prompt delivery: launcher failed", true),
            "startup_failed" => ("prompt delivery: CLI startup diagnostics", true),
            "driver_exited" => ("prompt delivery: CLI exited", false),
            "post_submit_failure" => ("prompt delivery: launcher reported a post-submit failure", true),
            _ => ("prompt delivery: unrecognised launcher step", false),
        };
        if degraded {
            tracing::warn!(run_id, driver = driver_name, step = %step.step, at_ms = step.at_ms, %detail, "{message}");
        } else {
            tracing::info!(run_id, driver = driver_name, step = %step.step, at_ms = step.at_ms, %detail, "{message}");
        }
    }
}

/// Bounded waits after the pane is up: driver-specific PTY evidence that
/// the CLI is up, then a driver hook/session event *or* a persisted
/// `transcript_path` on the current `work_runs` row that the driver
/// started, then evidence that it began a turn on its prompt.
pub(crate) async fn confirm_local_spawn(
    tmux_host: &TmuxWorkerHost,
    driver: &dyn crate::driver::AgentDriver,
    live_states: Option<&dyn crate::host::DriverSignals>,
    work_db: &WorkDb,
    run_id: &str,
    workspace_path: &Path,
    bounds: SpawnConfirmBounds,
) -> Result<()> {
    use super::spawn_confirmation::{SPAWN_CONFIRM_POLL, confirm_spawn_started, current_run_has_turn_start_evidence};

    let driver_name = driver.descriptor().name;
    let spec = driver.pane_monitor_spec();
    let started_at = boss_engine_utils::epoch_time::now_epoch_secs();
    let started = std::time::Instant::now();
    let last_capture = std::sync::Mutex::new(String::new());
    let home = driver.delivery_home(workspace_path, run_id);
    tracing::info!(run_id, %started_at, "composer readiness wait started");
    let mut result = confirm_spawn_started(
        driver_name,
        run_id,
        bounds.composer_timeout,
        bounds.turn_timeout,
        SPAWN_CONFIRM_POLL,
        || async {
            capture_shows_driver_ready(tmux_host.tmux(), tmux_host.session_name(), spec.as_ref(), &last_capture).await
        },
        || async { current_run_has_turn_start_evidence(work_db, live_states, run_id) },
    )
    .await;
    // Without a signal registry nothing can report a turn, so there is
    // nothing to wait for.
    if let (Ok(()), Some(signals)) = (&result, live_states) {
        tracing::info!(
            run_id,
            elapsed_ms = started.elapsed().as_millis() as u64,
            first_hook_event = ?signals.first_hook_event_for_run(run_id),
            "driver start confirmed; awaiting prompt submission",
        );
        result = confirm_prompt_phase(
            tmux_host,
            driver_name,
            signals,
            run_id,
            &home,
            bounds.prompt,
            PromptPhaseContext {
                last_capture: &last_capture,
                work_db,
            },
        )
        .await;
    }
    if let Some(marker) = crate::driver::initial_prompt::blocking_dialog_marker(&home) {
        result = Err(boss_tmux::BlockingDialogOnScreen { marker }.into());
    }
    // Whichever wait ended confirmation, say how far the launcher got.
    log_delivery_steps(run_id, driver_name, &home);
    let result = with_launcher_diagnostics(result, &home);
    if result.is_err() {
        tracing::warn!(run_id, %started_at, elapsed_ms = started.elapsed().as_millis() as u64,
            first_hook_event = ?live_states.and_then(|registry| registry.first_hook_event_for_run(run_id)),
            last_pane_text = %last_capture.lock().expect("capture mutex poisoned"),
            "spawn confirmation evidence at failure");
    }
    result
}

fn with_launcher_diagnostics(result: Result<()>, home: &Path) -> Result<()> {
    result.map_err(
        |error| match crate::driver::initial_prompt::startup_failure_diagnostics(home) {
            Some(detail) => error.context(detail),
            None => error,
        },
    )
}

/// Keep the last `4096` characters of `text` as the failure-diagnostics
/// snapshot, without splitting UTF-8 characters.
fn store_capture_snapshot(snapshot: &std::sync::Mutex<String>, text: &str) {
    let bounded: String = text
        .chars()
        .rev()
        .take(4096)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    *snapshot.lock().expect("capture mutex poisoned") = bounded;
}

/// One composer-readiness probe. The visible screen is read first (cheap,
/// the common hit); the 2000-line history capture runs only when the screen
/// misses (banner scrolled off by a long prompt or early tool output).
/// `snapshot` is updated right after each *successful* capture, before the
/// next command is awaited, so a stalled history read cannot lose the visible
/// text, and a failed capture never erases an earlier good snapshot.
pub(crate) async fn capture_shows_driver_ready(
    tmux: &boss_tmux::Tmux,
    session: &str,
    spec: Option<&boss_protocol::PaneMonitorSpec>,
    snapshot: &std::sync::Mutex<String>,
) -> bool {
    use super::spawn_confirmation::pane_shows_driver_ready;
    let ready = |text: &str| spec.is_some_and(|spec| pane_shows_driver_ready(text, spec));
    if let Ok(visible) = tmux.capture_pane(session).await {
        store_capture_snapshot(snapshot, &visible);
        if ready(&visible) {
            return true;
        }
    }
    if let Ok(history) = tmux.capture_pane_with_history(session).await {
        store_capture_snapshot(snapshot, &history);
        return ready(&history);
    }
    false
}
