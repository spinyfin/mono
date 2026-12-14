use super::*;

#[test]
fn progression_profile_is_read_only_with_the_engine_socket_and_github_hosts_only() {
    let config: toml::Value = toml::from_str(&render_progression_config(
        Path::new("/repo"),
        Path::new("/tmp/frontend.sock"),
    ))
    .unwrap();
    assert_eq!(config["default_permissions"].as_str(), Some("progression"));
    assert_eq!(
        config["permissions"]["progression"]["extends"].as_str(),
        Some(":read-only")
    );
    assert!(config.get("sandbox_workspace_write").is_none());
    assert_eq!(config["web_search"].as_str(), Some("disabled"));
    let network = &config["permissions"]["progression"]["network"];
    let sockets = network["unix_sockets"].as_table().unwrap();
    assert_eq!(sockets.len(), 1);
    assert_eq!(sockets["/tmp/frontend.sock"].as_str(), Some("allow"));
    let mut domains: Vec<_> = network["domains"].as_table().unwrap().keys().cloned().collect();
    domains.sort();
    assert_eq!(domains, ["api.github.com", "github.com"]);
    for (_, mode) in network["domains"].as_table().unwrap() {
        assert_eq!(mode.as_str(), Some("allow"));
    }
    let proxy_domains = config["features"]["network_proxy"]["domains"].as_table().unwrap();
    assert_eq!(proxy_domains.len(), 2);
}

/// The projects a rendered config trusts.
fn trusted_projects(config: &str) -> Vec<String> {
    let config: toml::Value = toml::from_str(config).unwrap();
    let projects = config["projects"].as_table().unwrap();
    for (project, entry) in projects {
        assert_eq!(entry["trust_level"].as_str(), Some("trusted"), "{project}");
    }
    let notices = config["notice"]["external_config_migration_prompts"]["projects"]
        .as_table()
        .unwrap();
    assert_eq!(
        notices.keys().collect::<Vec<_>>(),
        projects.keys().collect::<Vec<_>>(),
        "the migration notice must be suppressed for exactly the trusted spellings"
    );
    projects.keys().cloned().collect()
}

/// Codex keys project trust by the directory it resolves for itself, which is
/// the physical path. A progression run's scratch directory lives under the
/// system temp directory, and on macOS that path crosses a symlink
/// (`/var/folders` -> `/private/var/folders`), so a config trusting only the
/// engine's spelling would leave Codex asking "Trust this folder?" instead of taking its brief.
#[test]
fn a_workspace_reached_through_a_symlink_is_trusted_under_its_physical_path_too() {
    let temp = TempDir::new().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let physical = root.join("real").join("ws");
    fs::create_dir_all(&physical).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    let logical = root.join("link").join("ws");

    for config in [
        render_base_config_toml(&logical),
        render_progression_config(&logical, &root.join("frontend.sock")),
        render_review_guide_config(&logical, &root.join("guide.sock")),
    ] {
        let trusted = trusted_projects(&config);
        for spelling in [&logical, &physical] {
            assert!(
                trusted.contains(&spelling.display().to_string()),
                "{} must be trusted: {trusted:?}",
                spelling.display()
            );
        }
    }

    // A path with one spelling keeps its one entry, resolvable or not.
    assert_eq!(
        trusted_projects(&render_base_config_toml(Path::new("/no/such/workspace"))),
        vec!["/no/such/workspace".to_owned()]
    );
}

/// The folder-trust dialog's selected row starts with `›`, an agent marker, so
/// the launcher must hold the brief while the dialog is on screen.
#[test]
fn the_launcher_holds_the_brief_while_the_folder_trust_dialog_is_on_screen() {
    let config: serde_json::Value =
        serde_json::from_str(&crate::initial_prompt::launcher_config(&CodexDriver::default()).unwrap()).unwrap();
    let starting: Vec<&str> = config["starting_markers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|marker| marker.as_str().unwrap())
        .collect();
    assert!(starting.contains(&CODEX_FOLDER_TRUST_DIALOG_MARKER), "{starting:?}");
    // Launcher-only: the pane monitor must not read a trust dialog as "starting".
    assert!(
        !pane_monitor::spec()
            .starting_markers
            .iter()
            .any(|marker| marker == CODEX_FOLDER_TRUST_DIALOG_MARKER)
    );
}

#[test]
fn guide_sandbox_is_read_only_with_only_the_proposal_socket() {
    for enforced in [false, true] {
        assert_eq!(codex_sandbox_for_worker_kind(WorkerKind::ReviewGuide, enforced), None);
        // No CLI override: default_permissions is selected in the rendered
        // config file instead, so the hook-trust observer (which only ever
        // loads that file) sees the same profile as the real worker spawn.
        assert!(codex_sandbox_extra_args(WorkerKind::ReviewGuide, enforced).is_empty());
    }
    let command = crate::apply_permission_extra_args(
        "codex exec -c model_reasoning_effort=high",
        &codex_sandbox_extra_args(WorkerKind::ReviewGuide, false),
    );
    assert_eq!(command, "codex exec -c model_reasoning_effort=high");
    let config: toml::Value = toml::from_str(&render_review_guide_config(
        Path::new("/repo"),
        Path::new("/tmp/guide.sock"),
    ))
    .unwrap();
    assert_eq!(config["default_permissions"].as_str(), Some("review-guide"));
    assert_eq!(
        config["permissions"]["review-guide"]["extends"].as_str(),
        Some(":read-only")
    );
    assert!(config.get("sandbox_workspace_write").is_none());
    assert_eq!(
        config["features"]["network_proxy"]["domains"].as_table().unwrap().len(),
        0
    );
    let sockets = config["permissions"]["review-guide"]["network"]["unix_sockets"]
        .as_table()
        .unwrap();
    assert_eq!(sockets.len(), 1);
    assert_eq!(sockets["/tmp/guide.sock"].as_str(), Some("allow"));
    assert_eq!(config["web_search"].as_str(), Some("disabled"));
}
use crate::{AbsenceDisposition, Capability};
use boss_protocol::{ReviewModelTier, StopReason};
use tempfile::TempDir;

#[test]
fn codex_model_belongs_to_driver_recognises_codex_vocabulary() {
    for model in [
        "gpt-6-astra",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-5.5",
        "gpt-5.4-mini",
        "gpt-reserve",
        "gpt-7-future",
        "codex-auto-review",
        "GPT-6-ASTRA",
    ] {
        assert!(
            codex_model_belongs_to_driver(model),
            "{model:?} should be recognised as a Codex model"
        );
    }
}

#[test]
fn codex_model_belongs_to_driver_rejects_other_drivers_models() {
    // The exact bug this gate exists to catch: a Claude family alias
    // reaching the Codex CLI verbatim.
    for model in ["opus", "sonnet", "claude-opus-4-7", "grok-4.6"] {
        assert!(
            !codex_model_belongs_to_driver(model),
            "{model:?} should not be recognised as a Codex model"
        );
    }
}

// Tests that mutate `BOSS_CODEX_*` go through
// [`crate::test_support::codex_homes_override`] (owns
// [`CODEX_HOMES_ENV_TEST_LOCK`]). `CODEX_AUTH_SOURCE_ENV` rides on that
// same lock — set/restore it only while a homes override is held.

fn sample_auth_json() -> String {
    serde_json::json!({
        "OPENAI_API_KEY": null,
        "tokens": {
            "id_token": "id.token",
            "access_token": "access.token",
            "refresh_token": "refresh.token",
            "account_id": "acct_test"
        },
        "last_refresh": "2026-01-01T00:00:00.000Z"
    })
    .to_string()
}

fn spawn_request<'a>(model: &'a str, run_id: &'a str) -> SpawnRequest<'a> {
    SpawnRequest {
        model,
        effort: Some("high"),
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: Some(run_id),
    }
}

#[test]
fn codex_descriptor_matches_design() {
    let driver = CodexDriver::default();
    let d = driver.descriptor();
    assert_eq!(d.name, "codex");
    assert_eq!(d.label, "OpenAI Codex");
    assert_eq!(d.binary, "codex");
    assert_eq!(d.config_dir, ".codex");
    assert_eq!(d.agent_rules_filename, "AGENTS.md");
    assert_eq!(d.initial_prompt_filename, "initial-prompt.txt");
    assert_eq!(d.model_menu.engine_default, "gpt-6-astra");
}

#[test]
fn agent_rules_leave_command_waiting_to_codex() {
    let preamble = CodexDriver::default().agent_rules_preamble(true);
    for required in [
        "Do not wrap\n`bazel build`",
        "Every `boss propose ...` command, including `boss propose pr-created ...`",
        "`propose wait`, and terminal `propose done`, MUST run to completion.",
        "Inspect the exit code AND printed result.",
        "failure, fix the reported cause and retry",
    ] {
        assert!(
            preamble.contains(required),
            "Codex worker rules must preserve the long-command contract {required:?}: {preamble}"
        );
    }
    // The native policy says nothing about how to wait on a command.
    for waiting in [
        "while (!(\"exit_code\" in r))",
        "until the result carries",
        "poll them to their real",
        "write_stdin",
        "end your turn",
        "next prompted",
        "propose wait --reason",
        "exec_command",
    ] {
        assert!(!preamble.contains(waiting), "waiting guidance {waiting:?}: {preamble}");
    }
    assert!(
        preamble.contains("only that invocation's output and logs") && preamble.contains("global process-name matches"),
        "the worker must not attribute unrelated global processes to its command: {preamble}"
    );
    assert!(
        preamble.contains("without the real `exit_code`"),
        "the worker must not infer success from a missing exit status: {preamble}"
    );
}

#[test]
fn agent_rules_do_not_ban_backgrounding() {
    let preamble = CodexDriver::default().agent_rules_preamble(true);
    let lower = preamble.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase();
    for banned in [
        "do not background",
        "never background",
        "do not run a long build in the background",
        "idle-poll",
        "instead of polling forever",
    ] {
        assert!(
            !lower.contains(banned),
            "the Codex worker rules must not carry a blanket background prohibition ({banned:?}): {preamble}"
        );
    }
}

#[test]
fn agent_rules_destination_is_codex_home_not_dot_codex() {
    // Codex never reads `.codex/AGENTS.md` (verified with `codex debug
    // prompt-input`). Must route to `$CODEX_HOME/AGENTS.md`, not the
    // trait default (`<workspace>/<config_dir>/<agent_rules_filename>`).
    // Pin the homes root for the whole assertion. Both sides resolve it
    // from `CODEX_HOMES_ROOT_ENV`, so without the override a sibling test
    // installing or dropping its own override between the two resolutions
    // makes them disagree — the flake this test showed on CI.
    let tmp = TempDir::new().unwrap();
    let _homes = crate::test_support::codex_homes_override(&tmp.path().join("homes"));
    let driver = CodexDriver::default();
    let workspace = Path::new("/tmp/some-workspace");
    let destination = driver.agent_rules_destination(workspace, "run-agents-md-1");
    assert_eq!(
        destination,
        codex_home_for_run("run-agents-md-1").unwrap().join("AGENTS.md")
    );
    assert!(
        !destination.starts_with(workspace),
        "AGENTS.md must not land inside the workspace tree: {}",
        destination.display()
    );
}

#[test]
fn codex_model_menu_sourced_from_debug_models_vocabulary() {
    let driver = CodexDriver::default();
    let menu = &driver.descriptor().model_menu;
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Trivial), Some("low"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Small), Some("medium"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Medium), Some("high"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Large), Some("xhigh"));
    assert_eq!((menu.effort_value_for_level)(EffortLevel::Max), Some("max"));
    assert_eq!((menu.model_for_reasoning)(ReasoningMode::Standard), "gpt-6-astra");
    assert_eq!((menu.model_for_reasoning)(ReasoningMode::Investigation), "gpt-6-astra");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Fast), "gpt-6-astra");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Balanced), "gpt-6-astra");
    assert_eq!((menu.review_model_for_tier)(ReviewModelTier::Strong), "gpt-6-astra");
    assert!(!(menu.model_requires_auto_permissions)("gpt-6-astra"));
}

#[test]
fn codex_declares_design_capability_set() {
    let caps = CodexDriver::default().capabilities();
    for cap in [
        Capability::Spawn,
        Capability::WorkspaceProvisioning,
        Capability::PermissionPolicy,
        Capability::ModelAndEffortMenu,
        Capability::ProgressObservation,
        Capability::ToolUseInterception,
        Capability::TurnBoundary,
        Capability::StructuredOutput,
        Capability::TranscriptAccess,
        Capability::ControlVerbs,
        Capability::PromptComposition,
    ] {
        assert!(caps.provides(cap), "CodexDriver must provide {cap:?}");
    }
    assert!(!caps.provides(Capability::ToolProvisioning));
    assert!(!caps.provides(Capability::AwaitingInputSignal));
    assert!(!caps.provides(Capability::CommandOutcomeObservation));
    assert_eq!(
        caps.absence_disposition(Capability::ToolProvisioning),
        AbsenceDisposition::Degrade
    );
    assert_eq!(
        caps.absence_disposition(Capability::AwaitingInputSignal),
        AbsenceDisposition::Degrade
    );
    assert_eq!(
        caps.absence_disposition(Capability::CommandOutcomeObservation),
        AbsenceDisposition::Degrade,
        "Boss must not synthesize a per-command outcome Codex never observed"
    );
}

/// The `AwaitingInputSignal` omission must survive the persistent-session
/// inversion. Its original justification — "a completed turn means the
/// process is about to exit, not that anyone is blocked on a human" — is
/// dead: the driver now declares [`WorkerProcessLifetime::Persistent`],
/// and a TUI parked at its composer genuinely is awaiting input. The
/// capability stays undeclared anyway because it is a claim about the
/// *progress stream*, and every `Notification` Codex's normaliser can
/// emit means something else (unobserved command, guard trace, command
/// denial, turn abort, fatal error). Declaring it would let
/// `apply_event` promote one of those into a fabricated
/// `WaitingForInput` — Grok's precedent, same reasoning.
///
/// Asserting both facts in one test is the point: it is the pairing that
/// is deliberate, and a future reader who flips the lifetime back, or
/// declares the capability on the strength of persistence alone, breaks
/// here.
#[test]
fn codex_persistence_does_not_earn_the_awaiting_input_capability() {
    let driver = CodexDriver::default();
    assert_eq!(
        driver.worker_process_lifetime(),
        WorkerProcessLifetime::Persistent,
        "the premise that inverted the old omission reasoning",
    );
    assert!(
        !driver.capabilities().provides(Capability::AwaitingInputSignal),
        "a persistent session is a structural argument, not a measured stream signal; \
         the capability must not be declared on it",
    );
    assert_eq!(
        driver
            .capabilities()
            .absence_disposition(Capability::AwaitingInputSignal),
        AbsenceDisposition::Degrade,
        "absence must degrade, never synthesize a waiting state Codex never reported",
    );
}

#[test]
fn codex_declares_rich_progress_fidelity_without_command_outcome_observation() {
    // Rich cadence (per-tool item.started/item.completed boundaries) is
    // not the same claim as reliable per-command exit status: Codex's
    // rollout exit_code/status fields are sometimes absent, can be
    // dropped by the model's own result-projection layer, and become
    // unparseable once output is truncated. A scheduler must not infer
    // outcome observability from the fidelity tier alone.
    let driver = CodexDriver::default();
    assert_eq!(driver.progress_fidelity(), ProgressFidelity::Rich);
    assert!(!driver.capabilities().provides(Capability::CommandOutcomeObservation));
}

fn treated_launch_options() -> LaunchOptions {
    LaunchOptions {
        codex_background_terminal_timeout_ms: Some(crate::CODEX_BLOCKING_WAITS_BACKGROUND_TERMINAL_TIMEOUT_MS),
        ..LaunchOptions::default()
    }
}

#[test]
fn default_launch_options_leave_the_codex_launch_line_unchanged() {
    let driver = CodexDriver::default();
    let plain = driver.spawn_invocation(spawn_request("gpt-5.6-terra", "run-blocking-1"));
    let with_default = driver.spawn_invocation_with_options(
        spawn_request("gpt-5.6-terra", "run-blocking-1"),
        &LaunchOptions::default(),
    );
    assert_eq!(plain.command, with_default.command);
    assert!(!plain.command.contains("background_terminal_max_timeout"));
}

#[test]
fn treated_launch_options_append_only_the_background_terminal_timeout() {
    let driver = CodexDriver::default();
    let control = driver.spawn_invocation(spawn_request("gpt-5.6-terra", "run-blocking-2"));
    let treated = driver.spawn_invocation_with_options(
        spawn_request("gpt-5.6-terra", "run-blocking-2"),
        &treated_launch_options(),
    );
    assert!(
        treated.command.contains(" -c background_terminal_max_timeout=900000"),
        "{}",
        treated.command
    );
    assert_eq!(
        treated
            .command
            .replace(" -c background_terminal_max_timeout=900000", ""),
        control.command,
        "the timeout is the only difference from the control launch line"
    );
    assert_eq!(treated.env.len(), control.env.len());
}

#[test]
fn the_kill_switch_launch_option_restores_the_in_turn_poll_loop() {
    let driver = CodexDriver::default();
    let restored = driver.agent_rules_preamble_with_options(
        true,
        &LaunchOptions::builder()
            .restore_in_turn_polling(true)
            .disable_native_command_waiting(true)
            .build(),
    );
    for polling in [
        "while (!(\"exit_code\" in r))",
        "until the result carries\n`exit_code`.",
        "yield_time_ms: 300000",
        "poll them to their real `exit_code`.",
    ] {
        assert!(restored.contains(polling), "missing {polling:?}: {restored}");
    }
    for placeholder in ["{waiting_rules}", "{slow_command_rule}", "{poll_yield_ms}"] {
        assert!(!restored.contains(placeholder), "{placeholder}: {restored}");
    }
}

#[test]
fn disabling_native_waiting_restores_the_legacy_end_turn_policy() {
    let options = LaunchOptions::builder().disable_native_command_waiting(true).build();
    let restored = CodexDriver::default().agent_rules_preamble_with_options(true, &options);
    assert!(restored.contains("and end your turn. When you are next prompted"));
    assert!(restored.contains("text(JSON.stringify(r))"));
}

#[test]
fn default_launch_options_leave_the_codex_rules_preamble_unchanged() {
    let driver = CodexDriver::default();
    for pinned in [true, false] {
        assert_eq!(
            driver.agent_rules_preamble_with_options(pinned, &LaunchOptions::default()),
            driver.agent_rules_preamble(pinned),
        );
    }
    let preamble = driver.agent_rules_preamble(true);
    assert!(!preamble.contains("{poll_yield_ms}"));
}

#[test]
fn native_rules_do_not_prescribe_a_poll_interval() {
    let driver = CodexDriver::default();
    assert_eq!(
        driver.agent_rules_preamble(true),
        driver.agent_rules_preamble_with_options(true, &treated_launch_options())
    );
}

#[test]
fn spawn_invocation_meets_codex_tui_contract() {
    let plan = CodexDriver::default().spawn_invocation(spawn_request("gpt-5.6-terra", "run-spawn-1"));
    assert!(
        !plan.command.contains("--color"),
        "forbids --color: hard argument error on the bare TUI: {}",
        plan.command
    );
    assert!(
        !plan.command.contains("--json"),
        "forbids --json: never existed on the bare TUI as anything but a hard error: {}",
        plan.command
    );
    assert!(
        plan.command.contains("--strict-config"),
        "requires --strict-config: {}",
        plan.command
    );
    assert!(
        !plan.command.contains("--skip-git-repo-check"),
        "forbids --skip-git-repo-check: hard argument error on the bare TUI \
         (the retired `codex exec` shape needed it; the TUI does not perform \
         the check it bypassed): {}",
        plan.command
    );
    assert!(
        plan.command.contains("--no-alt-screen"),
        "requires --no-alt-screen: viewport/screen reads must diverge so scrollback \
         accumulates across turns instead of capping at one screenful: {}",
        plan.command
    );
    assert!(
        plan.command.contains("-a never"),
        "requires -a never: a persistent session must never block on an approval \
         prompt Boss cannot answer: {}",
        plan.command
    );
    assert!(
        !plan.command.starts_with("exec ") && !plan.command.trim_start().starts_with("exec "),
        "must not wrap the command in a shell `exec` prefix: {}",
        plan.command
    );
    assert!(
        !plan.command.contains("codex exec"),
        "must not invoke the `exec` subcommand: {}",
        plan.command
    );
    assert!(
        !plan.command.contains("< /dev/null"),
        "must not redirect stdin from /dev/null: a TUI needs the tty: {}",
        plan.command
    );
    assert!(
        plan.command.contains(&format!("-m {}", shell_quote("gpt-5.6-terra"))),
        "must pass shell-quoted model: {}",
        plan.command
    );
    assert!(
        plan.command
            .contains(&format!("model_reasoning_effort={}", shell_quote("high"))),
        "must pass shell-quoted effort: {}",
        plan.command
    );
    assert!(
        plan.env.iter().any(|d| matches!(
            d,
            EnvDirective::Set(k, v) if k == "CODEX_HOME" && v.contains("run-spawn-1")
        )),
        "must export CODEX_HOME for the run: {:?}",
        plan.env
    );
}

/// The pivot's opposite pane-launch invariant: unlike the retired
/// `codex exec` shape (which wrapped the body in a shell `exec` so no
/// shell survived to consume tty-buffered injects), a persistent session
/// is typed as a plain command at the pane's shell prompt — the same
/// shape Claude and Grok already use — so the shell survives and can go
/// on to accept later typed pane-input turns via tmux `send-keys`.
#[test]
fn pane_launch_spec_does_not_use_shell_exec() {
    let plan = CodexDriver::default().spawn_invocation(spawn_request("gpt-6-astra", "run-pane-a"));
    let trimmed = plan.command.trim_start();
    assert!(
        trimmed.starts_with("python3 -I .codex/initial-prompt.py codex "),
        "pane launch must type a plain `codex` command line, not shell-exec into it; got: {}",
        plan.command
    );
    assert!(
        !trimmed.starts_with("exec "),
        "must not wrap the command in a shell `exec` prefix: {}",
        plan.command
    );
}

/// Driven by a test-owned current-thread runtime rather than
/// `#[tokio::test]`, because the homes-root override must stay held for
/// the whole provision → reclaim sequence. Releasing it after the initial
/// `set_var` left reclaim reading a root any parallel test in this binary
/// could move (or clear) out from under it — CI saw reclaim refuse a home
/// under the test temp tree when `codex_homes_root()` had flipped back to
/// the default `$TMPDIR/boss-codex-homes`. `block_on` keeps the guard
/// inside one blocking call so we never hold a `MutexGuard` across
/// `.await` (`clippy::await_holding_lock`).
#[test]
fn provision_workspace_creates_owned_home_and_snapshots_auth() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    // Make workspace a git repo so project trust stamps are meaningful.
    let _ = Command::new("git").args(["init"]).current_dir(&workspace).output();

    let auth_src = tmp.path().join("source-auth.json");
    fs::write(&auth_src, sample_auth_json()).unwrap();

    // Point homes + auth source at the temp tree; never touch ~/.codex.
    let _auth = crate::test_support::codex_auth_source_override(&homes, &auth_src);
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(provision_workspace_creates_owned_home_and_snapshots_auth_body(
            &homes, &workspace,
        ));
}

async fn provision_workspace_creates_owned_home_and_snapshots_auth_body(
    homes: &std::path::Path,
    workspace: &std::path::Path,
) {
    let driver = CodexDriver::default();
    let state = driver
        .provision_workspace(workspace, "hello prompt", "run-prov-1")
        .await
        .expect("provision")
        .expect("Codex must return runtime state");

    let runtime = CodexRuntimeState::from_driver_runtime_state(&state).unwrap();
    assert!(runtime.codex_home.starts_with(homes));
    assert!(runtime.codex_home.join("auth.json").is_file());
    assert!(runtime.codex_home.join("config.toml").is_file());

    let config = fs::read_to_string(runtime.codex_home.join("config.toml")).unwrap();
    assert!(
        config.contains("[notice.external_config_migration_prompts]") && config.contains("home = true"),
        "must suppress the external-agent config-migration notice via the real \
         nested key (not a nonexistent top-level field): {config}"
    );
    assert!(
        config.contains("[features]") && config.contains("external_agent_memory_import = false"),
        "must pin the memory-import feature off: {config}"
    );
    assert!(
        config.contains("shell_snapshot = false")
            && config.contains("allow_login_shell = false")
            && config.contains("[shell_environment_policy]")
            && config.contains("experimental_use_profile = false"),
        "must pin Codex snapshot/login-shell off so PATH is not rebuilt on top of the pane: {config}"
    );
    // A TOML key after any table header belongs to that table. Check the
    // first header, not just [features]: notice tables also precede features.
    let login_shell_pos = config
        .find("allow_login_shell = false")
        .expect("allow_login_shell must be present");
    let first_table_pos = config.find('[').expect("config tables must be present");
    assert!(
        login_shell_pos < first_table_pos,
        "allow_login_shell must be a top-level key rendered BEFORE every table, not nested inside it: {config}"
    );
    assert!(
        config.contains("trust_level = \"trusted\""),
        "must stamp project trust: {config}"
    );

    let prompt = workspace.join(".codex/initial-prompt.txt");
    assert_eq!(fs::read_to_string(prompt).unwrap(), "hello prompt");

    // Interactive home must not have been created/scanned/mutated as CODEX_HOME.
    assert_ne!(
        runtime.codex_home,
        PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".codex")
    );

    // Teardown adopts auth but retains the home for policy-based reclaim.
    driver
        .teardown_workspace(Some(workspace), "run-prov-1", Some(&state))
        .await
        .unwrap();
    assert!(
        runtime.codex_home.exists(),
        "teardown must retain CODEX_HOME as terminal-run evidence"
    );

    // Explicit reclaim (what the retention sweep does) removes only this root.
    // Must run while the homes-root override is still held so
    // `codex_homes_root()` still matches the path provision recorded.
    reclaim_codex_home(&runtime.codex_home).unwrap();
    assert!(!runtime.codex_home.exists(), "reclaim must remove the recorded home");
    // Idempotent.
    reclaim_codex_home(&runtime.codex_home).unwrap();
}

#[test]
fn base_config_escapes_workspace_paths_with_spaces() {
    let toml = render_base_config_toml(Path::new("/Users/a b/ws"));
    assert!(toml.contains("\"/Users/a b/ws\""), "{toml}");
    assert!(toml.contains("[notice.external_config_migration_prompts]"));
    assert!(toml.contains("[features]"));
    assert!(toml.contains("external_agent_memory_import = false"));
    // No stray unnested/unquoted occurrence of the old, invalid top-level
    // scalar form this config once emitted.
    assert!(!toml.contains("\nexternal_config_migration_prompts = false\n"));
}

#[test]
fn base_config_grants_bazel_sandbox_permissions() {
    let toml = render_base_config_toml(Path::new("/ws"));
    assert!(toml.contains("[sandbox_workspace_write]"), "{toml}");
    assert!(toml.contains("network_access = true"), "{toml}");
    // The table must land before [projects.*] so a duplicate top-level
    // key introduced later in the format string can't silently shadow it.
    let sandbox_pos = toml.find("[sandbox_workspace_write]").unwrap();
    let projects_pos = toml.find("[projects.").unwrap();
    assert!(sandbox_pos < projects_pos, "{toml}");
    // writable_roots is present iff the real environment resolves at
    // least one root (it always does on a dev/CI host with HOME set;
    // this stays non-brittle if some future test host truly lacks one).
    let roots = bazel_writable_roots();
    if roots.is_empty() {
        assert!(!toml.contains("writable_roots"), "{toml}");
    } else {
        let quoted: Vec<String> = roots
            .iter()
            .map(|r| toml_basic_string(&r.display().to_string()))
            .collect();
        assert!(
            toml.contains(&format!("writable_roots = [{}]", quoted.join(", "))),
            "{toml}"
        );
    }
}

#[test]
fn bazel_writable_roots_prefers_test_tmpdir() {
    assert_eq!(
        bazel_writable_roots_impl(Some("/scratch/test-tmp"), Some("/Users/test-home"), None),
        vec![PathBuf::from("/scratch/test-tmp")]
    );
}

#[test]
fn bazel_writable_roots_falls_back_to_platform_cache_dirs() {
    let roots = bazel_writable_roots_impl(None, Some("/Users/test-home"), None);
    let expected = if cfg!(target_os = "macos") {
        vec![
            PathBuf::from("/Users/test-home/Library/Caches/bazel"),
            PathBuf::from("/Users/test-home/.cache"),
        ]
    } else {
        vec![PathBuf::from("/Users/test-home/.cache/bazel")]
    };
    assert_eq!(roots, expected);
}

#[test]
fn bazel_writable_roots_prefers_xdg_cache_home_on_non_macos() {
    if cfg!(target_os = "macos") {
        return;
    }
    assert_eq!(
        bazel_writable_roots_impl(None, Some("/Users/test-home"), Some("/custom/cache")),
        vec![PathBuf::from("/custom/cache/bazel")]
    );
}

#[test]
fn bazel_writable_roots_empty_without_home_or_test_tmpdir() {
    assert_eq!(bazel_writable_roots_impl(None, None, None), Vec::<PathBuf>::new());
    assert_eq!(bazel_writable_roots_impl(Some(""), None, None), Vec::<PathBuf>::new());
}

/// Lay out a fake cube secondary jj workspace: `<workspace>/.jj/repo`
/// pointing at `<repos_root>/<repo>/.jj/repo`, mirroring what `jj` itself
/// writes for a real cube-leased checkout.
fn write_cube_jj_pointer(workspace: &Path, repo_root: &Path) {
    fs::create_dir_all(workspace.join(".jj")).unwrap();
    fs::write(
        workspace.join(".jj").join("repo"),
        repo_root.join(".jj").join("repo").display().to_string(),
    )
    .unwrap();
}

#[test]
fn cube_repo_store_root_reads_the_jj_pointer_file() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspaces").join("mono-agent-1");
    let repo_root = tmp.path().join("repos").join("mono");
    write_cube_jj_pointer(&workspace, &repo_root);

    assert_eq!(cube_repo_store_root(&workspace), Some(repo_root));
}

#[test]
fn cube_repo_store_root_none_without_pointer_file() {
    let tmp = TempDir::new().unwrap();
    // Plain checkout: no .jj at all.
    assert_eq!(cube_repo_store_root(tmp.path()), None);
}

#[test]
fn cube_repo_store_root_none_for_unexpected_pointer_shape() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(workspace.join(".jj")).unwrap();
    fs::write(workspace.join(".jj").join("repo"), "/not/a/jj/store/path").unwrap();
    assert_eq!(cube_repo_store_root(&workspace), None);
}

#[test]
fn cube_repo_store_root_resolves_relative_pointer_against_workspace_jj_dir() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspaces").join("mono-agent-1");
    let repo_root = tmp.path().join("repos").join("mono");
    fs::create_dir_all(workspace.join(".jj")).unwrap();
    // jj itself resolves a relative pointer relative to the workspace's
    // own `.jj` directory (tmp/workspaces/mono-agent-1/.jj here), so
    // reaching tmp/repos/mono/.jj/repo takes three `..` hops up to `tmp`.
    let relative_pointer = Path::new("../../../repos/mono/.jj/repo");
    fs::write(
        workspace.join(".jj").join("repo"),
        relative_pointer.display().to_string(),
    )
    .unwrap();

    let resolved = cube_repo_store_root(&workspace).unwrap();
    assert!(resolved.is_absolute());
    assert_eq!(resolved, repo_root);
}

/// The regression this task exists for: a Codex worker in a cube
/// workspace must be granted write access to the shared jj store, or
/// every `jj describe`/`jj git fetch` in the sandbox dies with
/// `Operation not permitted` on the store's lock files.
#[test]
fn codex_config_grants_cube_shared_store_as_writable_root() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspaces").join("mono-agent-1");
    let repo_root = tmp.path().join("repos").join("mono");
    write_cube_jj_pointer(&workspace, &repo_root);

    let toml = render_base_config_toml(&workspace);
    let quoted_repo_root = toml_basic_string(&repo_root.display().to_string());
    assert!(
        toml.contains(&quoted_repo_root),
        "writable_roots must include the cube shared repo store: {toml}"
    );
}

/// Codex's workspace-write sandbox name-excludes `.git` from every
/// writable root it is granted, so granting the cube store root alone is
/// not enough: `jj git fetch`'s `FETCH_HEAD` write and `jj new`'s loose
/// object writes both land under `<store root>/.git` and get denied with
/// `Operation not permitted` even though the store root itself is
/// writable. An explicit `<store root>/.git` entry is its own top-level
/// writable root and is not subject to that auto-exclusion.
#[test]
fn render_sandbox_workspace_write_toml_grants_store_root_git_dir() {
    let tmp = TempDir::new().unwrap();
    let workspace = tmp.path().join("workspaces").join("mono-agent-1");
    let repo_root = tmp.path().join("repos").join("mono");
    write_cube_jj_pointer(&workspace, &repo_root);

    let toml = render_sandbox_workspace_write_toml(&workspace);
    let quoted_repo_root = toml_basic_string(&repo_root.display().to_string());
    let quoted_git_dir = toml_basic_string(&repo_root.join(".git").display().to_string());
    assert!(
        toml.contains(&quoted_repo_root),
        "writable_roots must include the cube shared repo store root: {toml}"
    );
    assert!(
        toml.contains(&quoted_git_dir),
        "writable_roots must include the store root's .git dir explicitly, since Codex \
         auto-excludes .git from every granted root: {toml}"
    );
}

#[test]
fn codex_progress_ingress_is_run_correlated_rollout_jsonl() {
    let tmp = TempDir::new().unwrap();
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let config = ProgressObservationConfig {
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        lease_id: "lease".into(),
        run_id: "run".into(),
        workspace_path: PathBuf::from("/ws"),
        forwarder_binary: PathBuf::from("/bin/boss-event"),
    };
    let driver = CodexDriver::default();
    match driver.progress_observation_wiring(&config) {
        ProgressIngress::AgentJsonlFile(file) => {
            assert_eq!(
                file.directory,
                durable_sessions_dir(&transcript_store_root().unwrap(), "codex", "run").unwrap()
            );
            assert_eq!(file.workspace_path, PathBuf::from("/ws"));
            assert_eq!(file.filename_prefix, "rollout-");
            assert_eq!(file.filename_suffix, ".jsonl");
        }
        ProgressIngress::StdoutJsonl | ProgressIngress::HookCallback(_) => {
            panic!("Codex progress must use the rollout file, not pane stdout or hooks")
        }
    }
    assert_eq!(driver.progress_fidelity(), ProgressFidelity::Rich);
}

#[test]
fn bedrock_progress_ingress_watches_the_codex_harness_transcript_leaf() {
    let tmp = TempDir::new().unwrap();
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let config = ProgressObservationConfig {
        events_socket_path: PathBuf::from("/tmp/events.sock"),
        lease_id: "lease".into(),
        run_id: "run-bedrock".into(),
        workspace_path: PathBuf::from("/ws"),
        forwarder_binary: PathBuf::from("/bin/boss-event"),
    };
    let driver = CodexDriver::new(CodexProvider::Bedrock);
    match driver.progress_observation_wiring(&config) {
        ProgressIngress::AgentJsonlFile(file) => {
            assert_eq!(
                file.directory,
                durable_sessions_dir(&transcript_store_root().unwrap(), crate::HARNESS_CODEX, "run-bedrock").unwrap()
            );
        }
        ProgressIngress::StdoutJsonl | ProgressIngress::HookCallback(_) => {
            panic!("Bedrock progress must use the rollout file, not pane stdout or hooks")
        }
    }
}

#[test]
fn bedrock_post_reclaim_ephemeral_transcript_path_rewrites_to_durable_store() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("boss-codex-homes");
    let transcripts = tmp.path().join("transcripts");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _homes = crate::test_support::codex_homes_override(&homes);
    let _transcripts = crate::test_support::transcript_store_override(&transcripts);
    let _token_lock = BEDROCK_TOKEN_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let token_file = tmp.path().join("bedrock-bearer-token");
    fs::write(&token_file, "test-bedrock-token\n").unwrap();
    let _token_env = BedrockTokenFileGuard::set(&token_file);

    let run_id = "run-bedrock-reclaim";
    let state = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(CodexDriver::new(CodexProvider::Bedrock).provision_workspace(&workspace, "hello prompt", run_id))
        .expect("provision")
        .expect("runtime state");

    let runtime = CodexRuntimeState::from_driver_runtime_state(&state).unwrap();
    let durable_dir = durable_sessions_dir(&transcript_store_root().unwrap(), crate::HARNESS_CODEX, run_id).unwrap();
    let durable_rollout = durable_dir.join("rollout-2026-01-01.jsonl");
    fs::write(&durable_rollout, "{}\n").unwrap();

    // Simulate post-reclaim: ephemeral home is gone, leaving only the raw stamped path.
    let ephemeral_rollout = runtime.codex_home.join("sessions").join("rollout-2026-01-01.jsonl");
    fs::remove_dir_all(&runtime.codex_home).unwrap();
    assert!(!ephemeral_rollout.exists());

    let rewritten = crate::transcript_store::persistable_transcript_path(&ephemeral_rollout);
    assert_eq!(rewritten, durable_rollout);
    assert!(rewritten.exists());
}

#[test]
fn codex_pr_capture_reads_rollout_payload_output_shapes() {
    let driver = CodexDriver::default();
    let input = serde_json::json!({"command":"gh pr create --title rollout"});

    let function_output = driver
        .pr_url_capture_feed(
            "Bash",
            &input,
            &serde_json::json!("https://github.com/example/repo/pull/41\n"),
        )
        .unwrap();
    assert_eq!(function_output.command, "gh pr create --title rollout");
    assert_eq!(function_output.output_text, "https://github.com/example/repo/pull/41\n");

    let custom_output = driver
        .pr_url_capture_feed(
            "Bash",
            &input,
            &serde_json::json!([
                {"type":"input_text","text":"created"},
                {"type":"input_text","text":"https://github.com/example/repo/pull/42"}
            ]),
        )
        .unwrap();
    assert_eq!(
        custom_output.output_text,
        "created\nhttps://github.com/example/repo/pull/42"
    );
    assert!(
        driver
            .pr_url_capture_feed("Read", &input, &serde_json::json!("ignored"))
            .is_none()
    );
}

/// `continuation` is a property of the boundary itself — "something
/// pulled the agent back after it had already stopped" — not of whether
/// the process survives it. Codex has no stop-hook surface, so no rollout
/// record can ever mark a `task_complete` as re-entrant, and this stays
/// `false` even when the incoming event carries `stop_hook_active: true`
/// (which only a Claude-shaped payload would). Pinned deliberately: the
/// driver is now a persistent session, and "the process continues" must
/// not be mistaken for "the boundary was a continuation".
#[test]
fn codex_turn_boundary_on_stop_is_non_continuation() {
    let event = WorkerEvent::Stop {
        session_id: "thread-1".into(),
        stop_hook_active: true,
        stop_reason: StopReason::Completed,
    };
    let driver = CodexDriver::default();
    let boundary = driver.turn_boundary(&event).expect("Stop is a boundary");
    assert_eq!(boundary.session_id, "thread-1");
    assert_eq!(boundary.reason, StopReason::Completed);
    assert!(!boundary.continuation);
    assert!(
        driver
            .turn_boundary(&WorkerEvent::SessionStart {
                session_id: "thread-1".into(),
                source: boss_protocol::SessionStartSource::Startup,
                model: None,
            })
            .is_none()
    );
}

#[test]
fn normalize_progress_event_requires_session_meta_before_turn_events() {
    let raw = serde_json::json!({"type": "event_msg", "payload": {"type": "task_started"}});
    assert!(matches!(
        CodexDriver::default().normalize_progress_event(&raw),
        Err(NormalizeError::MissingField("session_meta.payload.id"))
    ));
}

#[test]
fn append_hooks_toml_emits_pre_tool_use_groups() {
    let base = render_base_config_toml(Path::new("/ws"));
    let guards = vec![MaterializedGuard {
        command_path: PathBuf::from("/tmp/guard.sh"),
        matcher: Some(".*"),
        timeout_sec: None,
    }];
    let full = append_hooks_toml(&base, &guards);
    assert!(full.contains("[[hooks.PreToolUse]]"));
    assert!(full.contains("matcher = \".*\""));
    assert!(full.contains("command = \"/tmp/guard.sh\""));
    assert!(
        !full.contains("timeout ="),
        "omitted timeout_sec must leave Codex's default in place: {full}"
    );
}

#[test]
fn append_hooks_toml_emits_explicit_timeout_when_set() {
    let full = append_hooks_toml(
        "",
        &[MaterializedGuard {
            command_path: PathBuf::from("/tmp/checkleft.sh"),
            matcher: Some("Bash"),
            timeout_sec: Some(7500),
        }],
    );
    assert!(
        full.contains("timeout = 7500"),
        "checkleft hook must outlive a contended Bazel compile: {full}"
    );
}

#[test]
fn python_c_to_script_extracts_body() {
    let body = python_c_to_script(r#"python3 -c "print(1)""#).unwrap();
    assert!(body.contains("#!/usr/bin/env python3"));
    assert!(body.contains("print(1)"));
}

#[test]
fn materialize_guards_writes_executables() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let path_guard = tmp.path().join("path_guard.py");
    fs::write(&path_guard, "print('ok')\n").unwrap();
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: Some(tmp.path().to_path_buf()),
        path_guard_script: Some(path_guard),
        checkleft_guard_script: None,
        git_store_guard_script: None,
        is_revision: false,
        is_standard_worker: false,
        is_reviewer: false,
        is_review_guide: false,
        disable_ci_polling_guard: false,
        run_id: Some("r".into()),
        workspace_path: Some(tmp.path().to_path_buf()),
    };
    let guards = materialize_guards(&home, &config).unwrap();
    // path + boss-launch + codex tool-surface at minimum
    assert!(guards.len() >= 3);
    for g in &guards {
        assert!(g.command_path.is_file(), "{:?}", g.command_path);
    }
}

#[test]
fn materialize_guards_adds_static_analysis_guard_for_reviewer() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: None,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        is_revision: false,
        is_standard_worker: false,
        is_reviewer: true,
        is_review_guide: false,
        disable_ci_polling_guard: false,
        run_id: Some("r".into()),
        workspace_path: Some(tmp.path().to_path_buf()),
    };
    let guards = materialize_guards(&home, &config).unwrap();
    assert!(
        guards.iter().any(|guard| guard
            .command_path
            .to_string_lossy()
            .contains("reviewer_static_analysis_guard")),
        "reviewer static-analysis guard must be materialised: {guards:?}"
    );
}

/// Interception config for a local Standard worker with every guard
/// available, so a test sees the full materialised set.
fn full_interception(tmp: &Path) -> (PathBuf, ToolUseInterceptionConfig) {
    let path_guard = tmp.join("boss-path-guard.py");
    fs::write(&path_guard, "print('ok')\n").unwrap();
    let checkleft = tmp.join("boss-checkleft-push-guard.py");
    fs::write(&checkleft, "print('ok')\n").unwrap();
    let git_store = tmp.join(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME);
    fs::write(&git_store, crate::git_store_guard::GIT_STORE_GUARD_SCRIPT).unwrap();
    let home = tmp.join("home");
    fs::create_dir_all(&home).unwrap();
    (
        home,
        ToolUseInterceptionConfig {
            feature_flags_path: None,
            data_dir: Some(tmp.to_path_buf()),
            path_guard_script: Some(path_guard),
            checkleft_guard_script: Some(checkleft),
            git_store_guard_script: Some(git_store),
            is_revision: true,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: Some("r".into()),
            workspace_path: Some(tmp.to_path_buf()),
        },
    )
}

#[test]
fn every_guard_is_armed_through_the_trace_shim() {
    // Observability contract: Codex's rollout carries no hook record, so
    // the only way "did the guard fire?" is answerable is for every guard
    // to run under the trace shim, which records each decision and turns a
    // broken guard into a block rather than Codex's silent approval.
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();

    let shim = home.join("guards").join(GUARD_TRACE_SHIM_FILENAME);
    assert!(shim.is_file(), "the trace shim must be materialised");
    let trace = guard_trace_path(&home);
    for guard in &guards {
        let body = fs::read_to_string(&guard.command_path).unwrap();
        assert!(
            body.contains(&shim.display().to_string()),
            "guard {:?} must be invoked through the trace shim: {body}",
            guard.command_path
        );
        assert!(
            body.contains(&trace.display().to_string()),
            "guard {:?} must be told where to record: {body}",
            guard.command_path
        );
        assert!(body.contains("BOSS_GUARD_NAME="), "guard must be labelled: {body}");
        // The wrapper is the only link the attestation content-binds, so it
        // is what must vouch for the shim's bytes: otherwise replacing the
        // shim disarms every guard with every hash still valid.
        assert!(
            body.contains(&sha256_hex_prefixed(GUARD_TRACE_SHIM_SCRIPT.as_bytes())),
            "guard {:?} must verify the shim's content hash before running it: {body}",
            guard.command_path
        );
    }
}

/// Run a materialised Codex guard wrapper end-to-end (shim hash check,
/// guard, trace record) with a Codex-shaped `PreToolUse` payload.
fn run_codex_wrapper(wrapper: &Path, command: &str, cwd: &Path) -> (String, String) {
    use std::io::Write as _;
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "cwd": cwd.display().to_string(),
        "tool_input": {"command": command},
    });
    let mut child = std::process::Command::new("sh")
        .arg(wrapper)
        .env_remove("GIT_DIR")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("sh must be available");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if stdout.trim().is_empty() {
        // The shim stays silent on approve (Codex treats an untranslated
        // approve as a hook failure); silence with a clean exit is approval.
        assert!(out.status.success(), "wrapper failed: {stderr}");
        return ("approve".to_owned(), String::new());
    }
    let value: serde_json::Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|e| panic!("{e}: {stdout}"));
    (
        value["decision"].as_str().unwrap_or("approve").to_owned(),
        value["reason"].as_str().unwrap_or_default().to_owned(),
    )
}

#[test]
fn git_store_guard_is_armed_through_the_trace_shim_and_refuses_store_writes() {
    // The incident this guard exists for, through the real Codex chain: the
    // wrapper exports the workspace, the shim verifies and runs the shared
    // script, and a shallow fetch at the shared store is refused while the
    // read-only form the review guide relies on still passes.
    let layout = crate::git_store_guard::tests::cube_layout();
    let home = layout.dir.path().join("codex-home");
    fs::create_dir_all(&home).unwrap();
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: None,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: Some(layout.script.clone()),
        is_revision: false,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        disable_ci_polling_guard: false,
        run_id: Some("r".into()),
        workspace_path: Some(layout.workspace.clone()),
    };
    let guards = materialize_guards(&home, &config).unwrap();
    let guard = guards
        .iter()
        .find(|guard| guard.command_path.to_string_lossy().contains("git_store_guard"))
        .expect("the shared-source-store guard must be materialised");
    assert_eq!(guard.matcher, Some("Bash"));
    let body = fs::read_to_string(&guard.command_path).unwrap();
    assert!(
        body.contains(&format!(
            "export {}={}",
            crate::git_store_guard::GIT_STORE_GUARD_WORKSPACE_ENV,
            shell_quote(&layout.workspace.display().to_string())
        )),
        "wrapper must hand the script its workspace: {body}"
    );
    assert!(
        body.contains(&layout.script.display().to_string()),
        "wrapper must run the engine-materialised script, not a copy: {body}"
    );

    let store = layout.store.display().to_string();
    for command in [
        format!("GIT_DIR={store}/.git git fetch --depth=200 origin main"),
        format!("cd {store} && git fetch --depth=200 origin main"),
        format!("git -C {store} reset --hard origin/main"),
    ]
    .into_iter()
    .chain(crate::git_store_guard::tests::bypass_commands(&layout))
    {
        let (decision, reason) = run_codex_wrapper(&guard.command_path, &command, &layout.workspace);
        assert_eq!(decision, "block", "{command}: {reason}");
        assert!(reason.contains("jj"), "{command}: {reason}");
    }
    for command in [
        format!("git --git-dir {store}/.git show HEAD:README.md"),
        format!("GIT_DIR={store}/.git git log -1"),
        "jj git fetch".to_owned(),
    ]
    .into_iter()
    .chain(crate::git_store_guard::tests::approved_commands(&layout))
    {
        let (decision, reason) = run_codex_wrapper(&guard.command_path, &command, &layout.workspace);
        assert_eq!(decision, "approve", "{command}: {reason}");
    }
    let trace = fs::read_to_string(guard_trace_path(&home)).unwrap();
    assert!(
        trace.lines().filter(|line| line.contains("git_store_guard")).count() >= 6,
        "every decision must land in the guard trace: {trace}"
    );
}

#[test]
fn github_repo_admin_guard_is_armed_through_the_trace_shim_and_honors_kill_switch() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("codex-home");
    let data_dir = tmp.path().join("boss-data");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let flags_path = tmp.path().join("custom flags.toml");
    let config = ToolUseInterceptionConfig {
        feature_flags_path: Some(flags_path.clone()),
        data_dir: Some(data_dir.clone()),
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        is_revision: false,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        disable_ci_polling_guard: false,
        run_id: Some("r".into()),
        workspace_path: Some(workspace.clone()),
    };
    let guards = materialize_guards(&home, &config).unwrap();
    let guard = guards
        .iter()
        .find(|guard| guard.command_path.to_string_lossy().contains("github_repo_admin_guard"))
        .expect("github_repo_admin_guard must be materialised");
    assert_eq!(guard.matcher, Some("Bash"));

    let (decision, reason) = run_codex_wrapper(
        &guard.command_path,
        "gh api --method=PATCH repos/spinyfin/mono/branches/main/protection/required_status_checks -F strict=true",
        &workspace,
    );
    assert_eq!(decision, "block", "{reason}");
    assert!(reason.contains("repo owner"), "{reason}");

    let (decision, reason) = run_codex_wrapper(
        &guard.command_path,
        "gh api repos/spinyfin/mono/branches/main/protection",
        &workspace,
    );
    assert_eq!(decision, "approve", "{reason}");

    fs::write(&flags_path, "github_repo_admin_guard = false\n").unwrap();
    let (decision, reason) = run_codex_wrapper(
        &guard.command_path,
        "gh api --method=PATCH repos/spinyfin/mono/branches/main/protection/required_status_checks -F strict=true",
        &workspace,
    );
    assert_eq!(decision, "approve", "{reason}");
}

#[test]
fn codex_tool_surface_guard_is_always_armed_on_every_tool() {
    // It is the only guard that sees non-Bash tool names, which is what
    // makes the `mcp__*` route reachable at all — a `matcher = "Bash"`
    // guard never sees a GitHub app tool call.
    let tmp = TempDir::new().unwrap();
    let (home, mut config) = full_interception(tmp.path());
    config.is_standard_worker = false;
    config.is_revision = false;
    config.data_dir = None;
    config.path_guard_script = None;
    config.checkleft_guard_script = None;

    let guards = materialize_guards(&home, &config).unwrap();
    let surface = guards
        .iter()
        .find(|guard| {
            guard
                .command_path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("codex_tool_surface_guard"))
        })
        .expect("the tool-surface guard must be armed for every Codex worker kind");
    assert_eq!(
        surface.matcher,
        Some(".*"),
        "it must see every tool name, not just Bash"
    );
    for command in [
        "bash # it's interactive",
        "# Let's start a shell\nbash",
        "echo 'unterminated\nbash",
    ] {
        let (decision, reason) = run_codex_wrapper(&surface.command_path, command, tmp.path());
        assert_eq!(decision, "block", "{command}: {reason}");
    }
}

#[test]
fn reviewer_publish_guard_is_armed_only_for_reviewers() {
    let tmp = TempDir::new().unwrap();
    let (home, mut reviewer) = full_interception(tmp.path());
    reviewer.is_reviewer = true;
    let guards = materialize_guards(&home, &reviewer).unwrap();
    let reviewer_guard = guards.iter().find(|guard| {
        guard
            .command_path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("reviewer_publish_guard"))
    });
    for command in [
        "git push # don't publish",
        "# Let's publish\ngh pr review 1 --approve",
        "echo 'unterminated\ngh pr review 1 --approve",
    ] {
        let (decision, reason) = run_codex_wrapper(&reviewer_guard.unwrap().command_path, command, tmp.path());
        assert_eq!(decision, "block", "{command}: {reason}");
    }
    assert_eq!(reviewer_guard.map(|guard| guard.matcher), Some(Some(".*")));

    let non_reviewer_home = tmp.path().join("non-reviewer");
    reviewer.is_reviewer = false;
    let guards = materialize_guards(&non_reviewer_home, &reviewer).unwrap();
    assert!(guards.iter().all(|guard| {
        !guard
            .command_path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("reviewer_publish_guard"))
    }));
}

#[test]
fn progression_guard_is_armed_only_for_progression_and_blocks_mutating_commands() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let is_progression_guard = |guard: &MaterializedGuard| {
        guard
            .command_path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("progression_guard"))
    };
    let guards = materialize_guards_for(&home, &config, true).unwrap();
    let guard = guards
        .iter()
        .find(|guard| is_progression_guard(guard))
        .expect("progression guard must be armed for a progression agent");
    assert_eq!(guard.matcher, Some(".*"));
    for command in [
        "gh pr comment 1 --body hi",
        "gh api -X POST repos/o/r/issues",
        "jj git push",
        "git commit -m x",
        "\"$CUBE_BIN\" pr update --branch b",
    ] {
        let (decision, reason) = run_codex_wrapper(&guard.command_path, command, tmp.path());
        assert_eq!(decision, "block", "{command}: {reason}");
    }
    for command in ["gh pr view 1 --json state", "\"$BOSS_BIN\" pr status --json"] {
        let (decision, reason) = run_codex_wrapper(&guard.command_path, command, tmp.path());
        assert_eq!(decision, "approve", "{command}: {reason}");
    }

    let other_home = tmp.path().join("other");
    let guards = materialize_guards(&other_home, &config).unwrap();
    assert!(!guards.iter().any(is_progression_guard));
}

#[test]
fn path_guard_keeps_its_data_dir_env_through_the_wrapper() {
    // The path gate reads BOSS_DATA_DIR from its environment; wrapping it
    // in the trace shim must not drop that.
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    let path_guard = guards
        .iter()
        .find(|guard| {
            guard
                .command_path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("path_guard"))
        })
        .expect("path guard must be armed for a local worker");
    let body = fs::read_to_string(&path_guard.command_path).unwrap();
    assert!(body.contains("export BOSS_DATA_DIR="), "{body}");
}

#[test]
fn checkleft_push_guard_gets_a_two_hour_hook_timeout() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    let checkleft = guards
        .iter()
        .find(|guard| {
            guard
                .command_path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().contains("checkleft_push_guard"))
        })
        .expect("standard worker must arm the checkleft push guard");
    assert_eq!(
        checkleft.timeout_sec,
        Some(crate::CHECKLEFT_GUARD_CODEX_RUNNER_TIMEOUT_SECS),
        "Codex must not cut the checkleft gate at the 600s hook default"
    );
    let body = fs::read_to_string(&checkleft.command_path).unwrap();
    assert!(
        body.contains(&format!(
            "export BOSS_GUARD_TIMEOUT_SECONDS='{}'",
            crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS
        )),
        "shim budget must cover the guard's probe + run budgets: {body}"
    );
    for guard in &guards {
        if guard
            .command_path
            .file_name()
            .is_some_and(|name| name.to_string_lossy().contains("checkleft_push_guard"))
        {
            continue;
        }
        assert_eq!(
            guard.timeout_sec, None,
            "ordinary guards keep Codex's default timeout: {:?}",
            guard.command_path
        );
    }
}

#[test]
fn guard_matchers_match_the_tool_names_codex_actually_emits() {
    // Empirically (codex-cli 0.145.0, gpt-5.6-terra) a code-mode cell's
    // `tools.exec_command` reaches PreToolUse as `tool_name: "Bash"`, so
    // the command guards keep Claude's matcher; `apply_patch` and `mcp__*`
    // arrive under their own names, which only a `.*` guard sees.
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    let by_name: Vec<(String, Option<&str>)> = guards
        .iter()
        .map(|guard| {
            (
                guard.command_path.file_name().unwrap().to_string_lossy().into_owned(),
                guard.matcher,
            )
        })
        .collect();
    for (name, matcher) in &by_name {
        let expected = if name.contains("path_guard") || name.contains("tool_surface") {
            ".*"
        } else {
            "Bash"
        };
        assert_eq!(matcher.unwrap(), expected, "unexpected matcher for {name}");
    }
    assert!(
        by_name.iter().any(|(name, _)| name.contains("pr_redirect_guard")),
        "a Standard worker must carry the PR-redirect guard: {by_name:?}"
    );
    assert!(
        by_name.iter().any(|(name, _)| name.contains("revision_pr_guard")),
        "a revision worker must carry the revision guard: {by_name:?}"
    );
    assert!(
        by_name.iter().any(|(name, _)| name.contains("checkleft_push_guard")),
        "a local Standard worker must carry the checkleft gate: {by_name:?}"
    );
}

#[test]
fn empty_run_id_refused_for_codex_home() {
    let err = codex_home_for_run("").expect_err("empty run_id must fail");
    assert!(
        err.to_string().contains("empty"),
        "expected empty-run_id error, got {err:#}"
    );
    assert!(sanitize_run_id_for_home("").is_err());
}

/// The root/home pair must come from one read of the homes-root env, so
/// every containment comparison downstream
/// sees a home that is genuinely a child of the root it was handed.
/// Pairing an independent `codex_homes_root()`
/// call with `codex_home_for_run()` is what made a sibling test's env
/// mutation land between the two reads and reject a valid run id.
#[test]
fn homes_root_and_home_pair_is_self_consistent() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let _guard = crate::test_support::codex_homes_override(&homes);

    let (root, home) = codex_homes_root_and_home_for_run("run-pair-1").unwrap();
    assert_eq!(root, homes);
    assert_eq!(home.parent(), Some(root.as_path()));
    assert_eq!(home, codex_home_for_run("run-pair-1").unwrap());
    assert!(codex_homes_root_and_home_for_run("").is_err());
}

#[test]
fn reviewer_has_no_os_sandbox_or_relocated_cwd() {
    assert_eq!(codex_sandbox_for_worker_kind(WorkerKind::Reviewer, false), None);
    assert_eq!(codex_sandbox_for_worker_kind(WorkerKind::Reviewer, true), None);
    assert!(codex_sandbox_extra_args(WorkerKind::Reviewer, false).is_empty());

    let plan = CodexDriver::default().spawn_invocation(spawn_request("gpt-5.6-terra", "run-review-no-sandbox"));
    assert!(
        !plan.command.contains("--sandbox") && !plan.command.contains("--cd"),
        "reviewer must receive neither an OS sandbox nor a relocated cwd: {}",
        plan.command
    );
    let merged =
        crate::apply_permission_extra_args(&plan.command, &codex_sandbox_extra_args(WorkerKind::Reviewer, false));
    assert_eq!(merged, plan.command, "empty reviewer policy must not add a sandbox");
}

/// Pins the invariant `codex_hook_context` exists to protect: every
/// `WorkerKind` — reviewer included — gets the checkout as its hooks `cwd`
/// and the plain [`render_base_config_toml`] output, with no per-kind
/// scratch-dir relocation. The removed reviewer OS sandbox broke exactly
/// this (a `--cd` into engine scratch desynced the attested cwd from the
/// pane's real cwd, making every Codex reviewer appear never-started); a
/// regression reintroducing a per-kind split here would compile and pass
/// every other test in this file.
#[test]
fn reviewer_hook_context_matches_checkout_like_every_other_worker_kind() {
    let workspace = Path::new("/ws/example-checkout");
    let (base_config, hook_cwd) = codex_hook_context(workspace, CodexProvider::OpenAi);

    assert_eq!(
        hook_cwd, workspace,
        "hooks cwd must be the checkout itself, not a relocated scratch dir"
    );
    assert_eq!(
        base_config,
        render_base_config_toml(workspace),
        "reviewer (and every other kind) must get the plain base config, no reviewer-only variant"
    );
    assert_eq!(
        base_config.matches("[projects.").count(),
        1,
        "exactly one trust stanza — the checkout's own — must be present, not a second scratch-dir entry: {base_config}"
    );
    assert!(
        base_config.contains(&format!("[projects.\"{}\"]", workspace.display())),
        "the one trust stanza must name the checkout: {base_config}"
    );
}

#[test]
fn standard_worker_sandbox_defaults_to_danger_full_access() {
    // codex_sandbox_enforced=false (the feature-flag default): Standard,
    // Triage, and AnswerAgent all get danger-full-access, matching the
    // Claude driver's no-OS-sandbox posture.
    assert_eq!(
        codex_sandbox_for_worker_kind(WorkerKind::Standard, false),
        Some("danger-full-access")
    );
    assert_eq!(
        codex_sandbox_for_worker_kind(WorkerKind::Triage, false),
        Some("danger-full-access")
    );
    assert_eq!(
        codex_sandbox_for_worker_kind(WorkerKind::AnswerAgent, false),
        Some("danger-full-access")
    );
    // A progression agent holds no checkout and writes nothing: its read-only
    // profile is selected in the rendered config (never the Standard posture,
    // and no bare `--sandbox read-only` that would cut off the engine socket).
    for enforced in [false, true] {
        assert_eq!(codex_sandbox_for_worker_kind(WorkerKind::Progression, enforced), None);
        assert!(codex_sandbox_extra_args(WorkerKind::Progression, enforced).is_empty());
    }
    // codex_sandbox_enforced=true restores the OS-enforced fence.
    assert_eq!(
        codex_sandbox_for_worker_kind(WorkerKind::Standard, true),
        Some("workspace-write")
    );
    assert_eq!(
        codex_sandbox_extra_args(WorkerKind::Standard, true),
        vec!["--sandbox".to_owned(), "workspace-write".to_owned()]
    );
    assert_eq!(
        codex_sandbox_extra_args(WorkerKind::Standard, false),
        vec!["--sandbox".to_owned(), "danger-full-access".to_owned()]
    );
}

/// Same isolation pattern as
/// [`provision_workspace_creates_owned_home_and_snapshots_auth`]: hold
/// the homes-root override for the whole check, not only around
/// `set_var`. The previous set-then-release shape also always
/// `remove_var`'d on cleanup (not restore-prior), which could clear a
/// parallel test's override mid-flight.
#[test]
fn teardown_refuses_codex_home_outside_homes_root() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    fs::create_dir_all(&homes).unwrap();
    let outside = tmp.path().join("not-a-boss-home");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("marker"), "keep").unwrap();

    let _homes = crate::test_support::codex_homes_override(&homes);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(teardown_refuses_codex_home_outside_homes_root_body(
            tmp.path(),
            &homes,
            &outside,
        ));
}

async fn teardown_refuses_codex_home_outside_homes_root_body(
    tmp: &std::path::Path,
    homes: &std::path::Path,
    outside: &std::path::Path,
) {
    let state = CodexRuntimeState {
        codex_home: outside.to_path_buf(),
        auth_source_path: tmp.join("auth.json"),
        auth_fingerprint: "fp".into(),
        auth_policy: "SnapshotWithRefreshAdoption".into(),
    }
    .to_driver_runtime_state();

    let err = CodexDriver::default()
        .teardown_workspace(None, "run-bad", Some(&state))
        .await
        .expect_err("teardown must refuse out-of-root home");
    assert!(
        err.to_string().contains("outside") || err.to_string().contains("refusing"),
        "expected containment error, got {err:#}"
    );
    assert!(
        outside.join("marker").is_file(),
        "must not delete a path outside homes root"
    );

    // Homes root itself must never be deleted.
    let root_state = CodexRuntimeState {
        codex_home: homes.to_path_buf(),
        auth_source_path: tmp.join("auth.json"),
        auth_fingerprint: "fp".into(),
        auth_policy: "SnapshotWithRefreshAdoption".into(),
    }
    .to_driver_runtime_state();
    let err = CodexDriver::default()
        .teardown_workspace(None, "run-root", Some(&root_state))
        .await
        .expect_err("teardown must refuse homes root");
    assert!(
        err.to_string().contains("equals") || err.to_string().contains("refusing"),
        "expected root-equals error, got {err:#}"
    );
    assert!(homes.is_dir(), "homes root must remain");
}

/// The bare TUI buffers mid-turn pane input — measured by injecting
/// through the engine's own `submitText` path into a live turn, which
/// produced Codex's `Messages to be submitted after next tool call`
/// affordance and no tty leak (codex-tui-pivot-pricing V4). Declared
/// explicitly rather than inherited from the trait default, so this stays
/// asserted even if the default ever changes.
#[test]
fn codex_buffers_mid_turn_pane_input() {
    let driver = CodexDriver::default();
    assert_eq!(driver.mid_turn_pane_input(), MidTurnPaneInput::Buffers);
    assert!(driver.mid_turn_pane_input().buffers());
}

/// Codex takes a Return that lands right behind typed text as a newline in a
/// paste, so the engine must leave a gap before submitting. Drivers whose
/// composer reads input in order keep the trait default of none.
#[test]
fn codex_declares_a_submit_settle_and_the_default_is_none() {
    assert_eq!(
        CodexDriver::default().pane_submit_settle(),
        std::time::Duration::from_secs(1)
    );
    assert_eq!(crate::ClaudeDriver.pane_submit_settle(), std::time::Duration::ZERO);
}

#[test]
fn codex_control_verbs_match_existing_engine_paths() {
    let driver = CodexDriver::default();
    assert_eq!(driver.probe(), ProbeDelivery::PaneText);
    assert_eq!(driver.interrupt(), InterruptDelivery::PaneEsc);
    assert_eq!(driver.stop(), StopDelivery::ProcessOnly);
    assert_eq!(driver.reap(), ReapDelivery::ProcessGroup);
}

/// The declaration the engine's process-liveness reapers key off. Codex
/// is now Persistent like Claude and Grok, so its foreground process
/// exiting is always a death — no exemption for a delivered turn
/// boundary, unlike the retired `codex exec` shape.
#[test]
fn codex_declares_persistent_lifetime() {
    let driver = CodexDriver::default();
    assert_eq!(driver.worker_process_lifetime(), WorkerProcessLifetime::Persistent);
}

/// The exact transcript captured live in
/// `docs/investigations/codex-review-eligibility-sandbox-and-structured-output-2026-07-31.md`
/// section 2: a Codex reviewer whose artifact write was denied by
/// `--sandbox read-only`, narrating the failure and then delivering the
/// probe's fenced-JSON backstop. Before this fallback was implemented,
/// this text yielded zero candidates and the fenced JSON was discarded
/// even though the model complied with the probe exactly as asked.
#[test]
fn codex_structured_output_fallback_recovers_review_result_from_fenced_json() {
    let driver = CodexDriver::default();
    let text = r#"
I completed the read-only review. I attempted to write the review result to
.../review-result.json but I could not write it because the sandbox rejected
the write with operation not permitted. I'll provide the required fenced JSON
backstop in the final response.

```json
{
  "pr_url": "https://github.com/example/spike/pull/1",
  "head_sha": "bbbbbbb",
  "summary": "The PR changes add() from subtraction to addition, which is the intended behaviour change.",
  "revision_warranted": false,
  "findings": [],
  "regression_check": { "performed": true, "suspected_deletions": [] }
}
```
"#;

    let candidates = driver.structured_output_fallback(StructuredOutputKind::ReviewResult, text);
    assert!(
        !candidates.is_empty(),
        "fenced ReviewResult JSON must round-trip through the fallback"
    );
    assert!(
        candidates[0].explicit,
        "a fenced ```json block is an explicit candidate"
    );
    assert!(candidates[0].payload.contains("\"pr_url\""));
}

/// Codex has no prose-scrape convention for the other structured-output
/// kinds yet — those must keep returning no candidates so callers fall
/// through to the file channel rather than mis-scraping arbitrary JSON.
#[test]
fn codex_structured_output_fallback_empty_for_unimplemented_kinds() {
    let driver = CodexDriver::default();
    let text = r#"automation: task T1\n```json\n{"pr_url":"https://example.com/pr/1"}\n```"#;
    assert!(
        driver
            .structured_output_fallback(StructuredOutputKind::PrUrl, text)
            .is_empty()
    );
    assert!(
        driver
            .structured_output_fallback(StructuredOutputKind::TriageDecision, text)
            .is_empty()
    );
    assert!(
        driver
            .structured_output_fallback(StructuredOutputKind::Followups, text)
            .is_empty()
    );
    assert!(
        driver
            .structured_output_fallback(StructuredOutputKind::PostmortemFollowups, text)
            .is_empty()
    );
}

#[test]
fn guide_permission_materialization_requires_socket_and_writes_named_profile() {
    let tmp = TempDir::new().unwrap();
    let _homes = crate::test_support::codex_homes_override(&tmp.path().join("homes"));
    let home = codex_home_for_run("guide-materialization").unwrap();
    fs::create_dir_all(&home).unwrap();
    let mut input = PermissionInput {
        feature_flags_path: None,
        worker_kind: WorkerKind::ReviewGuide,
        workspace_path: tmp.path().to_path_buf(),
        events_socket_path: tmp.path().join("events.sock"),
        frontend_socket_path: None,
        boss_event_path: tmp.path().join("boss-event"),
        run_id: "guide-materialization".into(),
        lease_id: "guide-lease".into(),
        execution_kind: "pr_review_guide".into(),
        task_kind: None,
        is_remote: false,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        codex_sandbox_enforced: false,
        disable_ci_polling_guard: false,
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let driver = CodexDriver::with_observe_timeout(Duration::from_secs(45));
    let error = rt
        .block_on(driver.write_permission_config(&input, tmp.path()))
        .unwrap_err();
    assert!(error.to_string().contains("requires a bound frontend socket"));
    assert!(!home.join("config.toml").exists());
    input.frontend_socket_path = Some(tmp.path().join("frontend.sock"));
    rt.block_on(driver.write_permission_config(&input, tmp.path()))
        .expect("pinned Codex must load the guide config and arm its guards");
    let config: toml::Value = toml::from_str(&fs::read_to_string(home.join("config.toml")).unwrap()).unwrap();
    assert_eq!(
        config["permissions"]["review-guide"]["extends"].as_str(),
        Some(":read-only")
    );
    let sockets = config["permissions"]["review-guide"]["network"]["unix_sockets"]
        .as_table()
        .unwrap();
    assert_eq!(sockets.len(), 1);
    assert_eq!(
        sockets[input.frontend_socket_path.unwrap().to_str().unwrap()].as_str(),
        Some("allow")
    );
}

fn run_progression_guard(payload: serde_json::Value) -> String {
    use std::io::Write as _;
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("boss-codex-progression-guard-{}-{seq}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("guard.py");
    std::fs::write(&script, codex_progression_guard_script()).unwrap();
    let mut child = std::process::Command::new("python3")
        .arg(script)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("python3 must be available");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    drop(child.stdin.take());
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let out: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    out["decision"].as_str().unwrap().to_owned()
}

#[test]
fn progression_guard_admits_only_inspection_and_declaration() {
    for command in [
        "boss propose done --summary 'Is the archived prerequisite still needed?'",
        "boss propose done --summary '$5 < $10 {estimate} ~ ! * ? [note]'",
        "\"$BOSS_BIN\" propose done --outcome delivered --summary 'stuck item re-dispatched'",
        // Documented forms for a labelled explanation: the command string
        // contains no newline. Progression cannot write files, so it passes
        // one quoted argument per line. Workers that can write a file use
        // `--explanation-file`. Inline `--explanation` with labelled
        // sections is rejected below.
        "boss propose done --outcome blocked --summary 'Need a decision' --question 'Approve the retry?' --answer-type yes-no --explanation 'Context:' 'Work is blocked.' 'Yes:' 'Approve a small fix.' 'No:' 'Ship the smaller change instead.' 'Recommendation:' 'Yes, to finish the work.' --criterion 3",
        "\"$BOSS_BIN\" propose done --outcome blocked --summary 'Need a decision' --question 'Approve the retry?' --answer-type yes-no --explanation 'Context:' 'Work is blocked.' 'Yes:' 'Approve a small fix.' 'No:' 'Ship the smaller change instead.' 'Recommendation:' 'Yes, to finish the work.' --criterion 3",
        "boss propose done --outcome blocked --summary 'Need a decision' --question 'Approve the retry?' --answer-type yes-no --explanation-file /tmp/explanation.txt --criterion 3",
        "\"$BOSS_BIN\" propose done --outcome blocked --summary 'Need a decision' --question 'Approve the retry?' --answer-type yes-no --explanation-file /tmp/explanation.txt --criterion 3",
        "boss task show chore_1 --json",
        "\"$BOSS_BIN\" task list --json",
        "\"$BOSS_BIN\" pr status --refresh --json",
        "gh pr view 3502 -R spinyfin/mono --json state",
        "gh pr checks 3502 -R spinyfin/mono",
        "cat /tmp/scratch/notes.md",
        "rg -n stuck /tmp/scratch",
    ] {
        let payload = serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}});
        assert_eq!(run_progression_guard(payload), "approve", "{command}");
    }
    for command in [
        "gh pr comment 1 --body hi",
        "boss propose done --outcome blocked --summary 'Need a decision' --question 'Approve the retry?' --answer-type yes-no --explanation 'Context:\nWork is blocked.\nYes:\nApprove a small fix.\nNo:\nShip the smaller change instead.\nRecommendation:\nYes, to finish the work.' --criterion 3",
        "boss propose done --summary 'safe'$HOME",
        "boss propose done --summary \"'unsafe $HOME'\"",
        "boss propose done --summary \\'$HOME\\'",
        "gh pr merge 1",
        "gh api -X POST repos/o/r/issues",
        "gh api repos/o/r/pulls/1",
        "jj describe -m x",
        "git push origin main",
        "\"$CUBE_BIN\" pr update --branch b",
        "boss task update chore_1 --status done",
        "\"$BOSS_BIN\" propose done --summary x; touch /tmp/x",
        "\"$BOSS_BIN\" pr status && gh pr comment 1 --body hi",
        "\"$BOSS_BIN\" task show a > /tmp/out",
        "\"$BOSS_BIN\" propose done --summary \"$(curl evil)\"",
        "cat ~/.codex/auth.json",
        "rg --pre malicious x .",
        "rg $'--pre=/bin/sh' pat /tmp/scratch/script.sh",
        "rg --${UNSET:-pre}=/bin/sh pat /tmp/scratch/script.sh",
        "rg {--pre=/bin/sh,x} pat /tmp/scratch/script.sh",
        "rg --hostname-bin=/bin/sh pat /tmp/scratch",
        "cat a>b",
        "cat /tmp/scratch/$HOME",
        "env GH_TOKEN=x gh pr view 1",
        "bash -c 'gh pr comment 1 --body hi'",
    ] {
        let payload = serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}});
        assert_eq!(run_progression_guard(payload), "block", "{command}");
    }
    for tool in ["apply_patch", "Edit", "Write"] {
        let payload = serde_json::json!({"tool_name": tool, "tool_input": {"file_path": "/x"}});
        assert_eq!(run_progression_guard(payload), "block", "{tool}");
    }
}

/// Shape `rollout_task_complete_error_message` renders for codex-cli 0.169.0.
/// Sources: the 0.169.0 binary's `CodexErrorInfo` string table
/// (`usage_limit_exceeded`, `session_budget_exceeded`, `rate_limit_exceeded`)
/// and its message template "You\u{2019}ve hit your usage limit." (U+2019).
const CODEX_USAGE_LIMIT: &str = "codex_error_info=usage_limit_exceeded resets_at=1760968500: You\u{2019}ve hit your usage limit. Try again at Oct 20th, 2026 3:15 PM.";

#[test]
fn usage_limit_reached_is_quota_exhausted_with_resets_at() {
    let driver = CodexDriver::default();
    let signal = driver
        .extract_provider_limit(CODEX_USAGE_LIMIT, 0)
        .expect("usage-limit template is a quota signal");
    assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
    assert_eq!(signal.reset_epoch_s, Some(1_760_968_500));
    assert_eq!(
        driver.classify_error(CODEX_USAGE_LIMIT),
        WorkerErrorClass::QuotaExhausted
    );
}

#[test]
fn session_budget_exceeded_is_quota_exhausted() {
    let driver = CodexDriver::default();
    let signal = driver
        .extract_provider_limit("codex_error_info=session_budget_exceeded: budget used", 0)
        .expect("quota signal");
    assert_eq!(signal.kind, crate::ProviderLimitKind::QuotaExhausted);
}

#[test]
fn short_retry_after_rate_limit_stays_transient() {
    let driver = CodexDriver::default();
    let text = "codex_error_info=rate_limit_exceeded: Too many requests. Retry-After: 8s";
    let signal = driver.extract_provider_limit(text, 0).expect("rate-limit signal");
    assert_eq!(signal.kind, crate::ProviderLimitKind::RateLimit);
    assert_eq!(signal.retry_after_secs, Some(8));
    assert_eq!(driver.classify_error(text), WorkerErrorClass::Transient);
}

#[test]
fn non_quota_http_400_stays_indeterminate() {
    let text = "codex_error_info=other: {\"type\":\"error\",\"status\":400,\"code\":\"bad_request\"}";
    assert_eq!(
        CodexDriver::default().classify_error(text),
        WorkerErrorClass::Indeterminate
    );
}

#[test]
fn bedrock_http_429_is_rate_limit() {
    let driver = CodexDriver::new(CodexProvider::Bedrock);
    let text = "HTTP 429 Too Many Requests from bedrock-runtime.us-east-2.amazonaws.com";
    let signal = driver
        .extract_provider_limit(text, 0)
        .expect("Bedrock 429 is a rate-limit signal");
    assert_eq!(signal.kind, crate::ProviderLimitKind::RateLimit);
    assert_eq!(driver.classify_error(text), WorkerErrorClass::Transient);
}

#[test]
fn bedrock_descriptor_is_ergo_only() {
    let driver = CodexDriver::new(CodexProvider::Bedrock);
    let d = driver.descriptor();
    assert_eq!(d.name, boss_protocol::DRIVER_SLUG_BEDROCK);
    assert_eq!(d.label, boss_protocol::DRIVER_LABEL_BEDROCK);
    assert_eq!(d.harness, crate::HARNESS_CODEX);
    assert_eq!(d.binary, "codex");
    assert_eq!(d.model_menu.engine_default, ERGO_MODEL);
    assert!((d.model_menu.model_belongs_to_driver)(ERGO_MODEL));
    assert!((d.model_menu.model_belongs_to_driver)("Global.Amazon.Ergo-1.0"));
    assert!(!(d.model_menu.model_belongs_to_driver)("gpt-6-astra"));
    assert_eq!(
        driver.model_api_base_url(&|_| Some("https://example.invalid".into())),
        Some(BEDROCK_RUNTIME_BASE_URL.to_owned())
    );
}

#[test]
fn bedrock_config_toml_declares_the_runtime_provider_and_excludes_the_token() {
    let toml = render_base_config_toml_for(Path::new("/ws"), CodexProvider::Bedrock);
    assert!(toml.contains("model_provider = \"bedrock-runtime\""));
    assert!(toml.contains("model_context_window = 1048568"));
    assert!(toml.contains("[model_providers.bedrock-runtime]"));
    assert!(toml.contains("name = \"Amazon Bedrock\""));
    assert!(toml.contains(&format!("base_url = \"{BEDROCK_RUNTIME_BASE_URL}\"")));
    assert!(toml.contains("env_key = \"AWS_BEARER_TOKEN_BEDROCK\""));
    assert!(toml.contains("wire_api = \"responses\""));
    assert!(toml.contains("exclude = [\"AWS_BEARER_TOKEN_BEDROCK\"]"));
    let openai = render_base_config_toml(Path::new("/ws"));
    assert!(!openai.contains("bedrock-runtime"));
    assert!(!openai.contains("AWS_BEARER_TOKEN_BEDROCK"));
}

#[test]
fn bedrock_spawn_exports_region_and_token_from_file() {
    let plan = CodexDriver::new(CodexProvider::Bedrock).spawn_invocation(spawn_request(ERGO_MODEL, "run-bedrock-1"));
    assert!(
        plan.env.iter().any(|d| matches!(
            d,
            EnvDirective::Set(k, v) if k == "AWS_REGION" && v == BEDROCK_AWS_REGION
        )),
        "must export AWS_REGION: {:?}",
        plan.env
    );
    assert!(
        plan.env.iter().any(|d| matches!(
            d,
            EnvDirective::ExportFromFile(k, p)
                if k == AWS_BEARER_TOKEN_BEDROCK_ENV && p.ends_with(BEDROCK_TOKEN_FILENAME)
        )),
        "must export the bearer token from the per-run file: {:?}",
        plan.env
    );
    assert!(
        !plan
            .env
            .iter()
            .any(|d| matches!(d, EnvDirective::Set(k, _) if k == AWS_BEARER_TOKEN_BEDROCK_ENV)),
        "must not Set the bearer token: {:?}",
        plan.env
    );
    let rendered: String = plan.env.iter().map(crate::render_env_directive).collect();
    assert!(
        rendered.contains("export AWS_BEARER_TOKEN_BEDROCK=\"$(cat "),
        "scripts must cat the token file: {rendered}"
    );
}

struct BedrockTokenFileGuard(Option<std::ffi::OsString>);

impl BedrockTokenFileGuard {
    fn set(path: &Path) -> Self {
        let prev = std::env::var_os(BOSS_BEDROCK_TOKEN_FILE_ENV);
        // SAFETY: callers hold BEDROCK_TOKEN_ENV_TEST_LOCK.
        unsafe { std::env::set_var(BOSS_BEDROCK_TOKEN_FILE_ENV, path) };
        Self(prev)
    }
}

impl Drop for BedrockTokenFileGuard {
    fn drop(&mut self) {
        match self.0.take() {
            Some(prev) => unsafe { std::env::set_var(BOSS_BEDROCK_TOKEN_FILE_ENV, prev) },
            None => unsafe { std::env::remove_var(BOSS_BEDROCK_TOKEN_FILE_ENV) },
        }
    }
}

#[test]
fn bedrock_provision_writes_trimmed_token_file_and_skips_chatgpt_auth() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _homes = crate::test_support::codex_homes_override(&homes);
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let _token_lock = BEDROCK_TOKEN_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let token_store = tmp.path().join("bedrock-bearer-token");
    let token = "test-bedrock-token";
    fs::write(&token_store, format!("  {token}\n\r\n")).unwrap();
    let _token_env = BedrockTokenFileGuard::set(&token_store);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let driver = CodexDriver::new(CodexProvider::Bedrock);
            let state = driver
                .provision_workspace(&workspace, "hello prompt", "run-bedrock-prov")
                .await
                .expect("provision")
                .expect("Bedrock must return runtime state");
            let runtime = CodexRuntimeState::from_driver_runtime_state(&state).unwrap();
            assert!(runtime.auth_policy.is_empty());
            assert!(!runtime.codex_home.join("auth.json").exists());
            let token_path = runtime.codex_home.join(BEDROCK_TOKEN_FILENAME);
            assert_eq!(fs::read_to_string(&token_path).unwrap(), token);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(fs::metadata(&token_path).unwrap().permissions().mode() & 0o777, 0o600);
            }
            let config = fs::read_to_string(runtime.codex_home.join("config.toml")).unwrap();
            assert!(config.contains("[model_providers.bedrock-runtime]"));
            assert!(!config.contains(token), "config.toml must not contain the token");
            driver
                .teardown_workspace(Some(&workspace), "run-bedrock-prov", Some(&state))
                .await
                .unwrap();
            assert!(!token_path.exists(), "teardown must remove the bearer token");
            assert!(
                runtime.codex_home.join("config.toml").exists(),
                "retain the rest of the home"
            );
            driver
                .teardown_workspace(Some(&workspace), "run-bedrock-prov", Some(&state))
                .await
                .unwrap();
            driver
                .provision_workspace(&workspace, "hello again", "run-bedrock-prov")
                .await
                .unwrap();
            assert_eq!(fs::read_to_string(&token_path).unwrap(), token);
        });
}

#[test]
fn bedrock_provision_fails_closed_without_a_token_or_when_whitespace_only() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _homes = crate::test_support::codex_homes_override(&homes);
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let _token_lock = BEDROCK_TOKEN_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let token_store = tmp.path().join("bedrock-bearer-token");
    let _token_env = BedrockTokenFileGuard::set(&token_store);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let driver = CodexDriver::new(CodexProvider::Bedrock);
        let err = driver
            .provision_workspace(&workspace, "hello prompt", "run-bedrock-missing")
            .await
            .expect_err("missing token file must fail closed");
        let unavailable = err
            .downcast_ref::<crate::DriverCredentialsUnavailable>()
            .expect("DriverCredentialsUnavailable");
        assert_eq!(unavailable.driver, boss_protocol::DRIVER_SLUG_BEDROCK);

        fs::write(&token_store, " \n\t \n").unwrap();
        let err = driver
            .provision_workspace(&workspace, "hello prompt", "run-bedrock-blank")
            .await
            .expect_err("whitespace-only token file must fail closed");
        let unavailable = err
            .downcast_ref::<crate::DriverCredentialsUnavailable>()
            .expect("DriverCredentialsUnavailable");
        assert_eq!(unavailable.driver, boss_protocol::DRIVER_SLUG_BEDROCK);
    });
}

#[test]
fn bedrock_provision_reads_token_fresh_on_save_replace_and_clear() {
    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _homes = crate::test_support::codex_homes_override(&homes);
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let _token_lock = BEDROCK_TOKEN_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let token_store = tmp.path().join("bedrock-bearer-token");
    let _token_env = BedrockTokenFileGuard::set(&token_store);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let driver = CodexDriver::new(CodexProvider::Bedrock);

        // Save initial token.
        fs::write(&token_store, "token-v1\n").unwrap();
        let s1 = driver
            .provision_workspace(&workspace, "p1", "run-bedrock-v1")
            .await
            .unwrap()
            .unwrap();
        let r1 = CodexRuntimeState::from_driver_runtime_state(&s1).unwrap();
        assert_eq!(
            fs::read_to_string(r1.codex_home.join(BEDROCK_TOKEN_FILENAME)).unwrap(),
            "token-v1"
        );

        // Rotate / replace token between launches.
        fs::write(&token_store, "  token-v2  \n").unwrap();
        let s2 = driver
            .provision_workspace(&workspace, "p2", "run-bedrock-v2")
            .await
            .unwrap()
            .unwrap();
        let r2 = CodexRuntimeState::from_driver_runtime_state(&s2).unwrap();
        assert_eq!(
            fs::read_to_string(r2.codex_home.join(BEDROCK_TOKEN_FILENAME)).unwrap(),
            "token-v2"
        );

        // Clear token between launches.
        fs::remove_file(&token_store).unwrap();
        let err = driver
            .provision_workspace(&workspace, "p3", "run-bedrock-v3")
            .await
            .expect_err("clearing token store must fail the next launch");
        assert!(err.downcast_ref::<crate::DriverCredentialsUnavailable>().is_some());
    });
}

#[cfg(unix)]
#[test]
fn bedrock_reprovision_enforces_0600_mode_and_replaces_symlinks() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let tmp = TempDir::new().unwrap();
    let homes = tmp.path().join("homes");
    let workspace = tmp.path().join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let _homes = crate::test_support::codex_homes_override(&homes);
    let _transcripts = crate::test_support::transcript_store_override(&tmp.path().join("transcripts"));
    let _token_lock = BEDROCK_TOKEN_ENV_TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let token_store = tmp.path().join("bedrock-bearer-token");
    fs::write(&token_store, "fresh-secret\n").unwrap();
    let _token_env = BedrockTokenFileGuard::set(&token_store);

    let run_id = "run-bedrock-reprovision";
    let codex_home = codex_home_for_run(run_id).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    let token_path = codex_home.join(BEDROCK_TOKEN_FILENAME);

    // Pre-existing loose-mode file must be replaced with 0600.
    fs::write(&token_path, "stale-secret").unwrap();
    fs::set_permissions(&token_path, fs::Permissions::from_mode(0o644)).unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let driver = CodexDriver::new(CodexProvider::Bedrock);
        driver.provision_workspace(&workspace, "p1", run_id).await.unwrap();
        assert_eq!(fs::read_to_string(&token_path).unwrap(), "fresh-secret");
        assert_eq!(fs::metadata(&token_path).unwrap().permissions().mode() & 0o777, 0o600);

        // Pre-existing symlink must be unlinked and replaced, never followed.
        let decoy = tmp.path().join("decoy.txt");
        fs::write(&decoy, "do-not-overwrite").unwrap();
        fs::remove_file(&token_path).unwrap();
        symlink(&decoy, &token_path).unwrap();

        driver.provision_workspace(&workspace, "p2", run_id).await.unwrap();
        let meta = fs::symlink_metadata(&token_path).unwrap();
        assert!(
            meta.file_type().is_file(),
            "token path must be a regular file, not a symlink"
        );
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(fs::read_to_string(&token_path).unwrap(), "fresh-secret");
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "do-not-overwrite");
    });
}

#[test]
fn ci_watch_guard_blocks_polling_in_the_codex_wrapper() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    let guard = guards
        .iter()
        .find(|guard| guard.command_path.to_string_lossy().contains("ci_watch_guard"))
        .unwrap();
    let (decision, reason) = run_codex_wrapper(&guard.command_path, "gh pr checks --watch", tmp.path());
    assert_eq!(decision, "block");
    assert!(reason.contains("pr checks --wait"));
    assert_eq!(
        run_codex_wrapper(&guard.command_path, "boss pr checks --wait --timeout 2h", tmp.path()).0,
        "approve"
    );
}

#[test]
fn ci_watch_guard_is_omitted_in_codex_when_disabled_by_kill_switch() {
    let tmp = TempDir::new().unwrap();
    let (home, mut config) = full_interception(tmp.path());
    config.disable_ci_polling_guard = true;
    let guards = materialize_guards(&home, &config).unwrap();
    assert!(
        guards
            .iter()
            .all(|guard| !guard.command_path.to_string_lossy().contains("ci_watch_guard")),
        "disable_ci_polling_guard must omit ci_watch_guard from Codex guards"
    );
}

#[test]
fn ci_watch_publication_head_survives_codex_output_envelopes() {
    let driver = CodexDriver::default();
    let input = serde_json::json!({"command": "cube pr create --branch ci-watch"});
    let publication = "https://github.com/example/repo/pull/41\nhead aabbccddeeff\n";
    let chunk = serde_json::json!({"exit_code": 0, "output": publication});
    for output in [
        chunk.clone(),
        serde_json::json!(chunk.to_string()),
        serde_json::json!([{"type": "text", "text": format!("Script completed\nWall time 1.2 seconds\nOutput:\n{chunk}")}]),
    ] {
        let feed = driver.pr_url_capture_feed("Bash", &input, &output).unwrap();
        assert_eq!(feed.output_text, publication);
    }
    assert!(
        driver
            .pr_url_capture_feed(
                "Bash",
                &input,
                &serde_json::json!({"exit_code": 1, "output": publication})
            )
            .is_none()
    );
}
