use super::*;

#[path = "codex/chain_deadline_tests.rs"]
mod chain_deadline_tests;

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
    assert_eq!(crate::prompt_cache_retention_for(d.name), None);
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
fn default_launch_options_leave_the_codex_rules_preamble_unchanged() {
    let driver = CodexDriver::default();
    for pinned in [true, false] {
        assert_eq!(
            driver.agent_rules_preamble_with_options(pinned, &LaunchOptions::default()),
            driver.agent_rules_preamble(pinned),
        );
    }
    let preamble = driver.agent_rules_preamble(true);
    for placeholder in ["{waiting_rules}", "{slow_command_rule}", "{poll_yield_ms}"] {
        assert!(!preamble.contains(placeholder), "{placeholder}: {preamble}");
    }
}

#[test]
fn native_rules_do_not_prescribe_a_poll_interval() {
    let preamble = CodexDriver::default().agent_rules_preamble(true);
    for legacy in [
        "yield_time_ms: 300000",
        "while (!(\"exit_code\" in r))",
        "propose wait --reason",
        "end your turn",
    ] {
        assert!(!preamble.contains(legacy), "unexpected {legacy:?}: {preamble}");
    }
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
        ProgressIngress::HookCallback(_) => {
            panic!("Codex progress must use the rollout file, not hooks")
        }
    }
    assert_eq!(driver.progress_fidelity(), ProgressFidelity::Rich);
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
        run_id: Some("r".into()),
        workspace_path: Some(tmp.path().to_path_buf()),
    };
    let guards = materialize_guards(&home, &config).unwrap();
    assert_eq!(guards.len(), 1, "one chain process must cover the whole guard set");
    assert!(guards[0].command_path.is_file(), "{:?}", guards[0].command_path);
    let manifest = chain_manifest(&home);
    let names: Vec<&str> = manifest["guards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|guard| guard["name"].as_str().unwrap())
        .collect();
    assert!(names.iter().any(|name| name.contains("path_guard")), "{names:?}");
    assert!(names.iter().any(|name| name.contains("boss_launch_guard")), "{names:?}");
    assert!(
        names.iter().any(|name| name.contains("codex_tool_surface_guard")),
        "{names:?}"
    );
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
        run_id: Some("r".into()),
        workspace_path: Some(tmp.path().to_path_buf()),
    };
    materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    assert!(
        manifest["guards"].as_array().unwrap().iter().any(|guard| guard["name"]
            .as_str()
            .is_some_and(|name| name.contains("reviewer_static_analysis_guard"))),
        "reviewer static-analysis guard must be materialised: {manifest}"
    );
}

fn chain_manifest(home: &Path) -> serde_json::Value {
    let path = home.join("guards").join(guard_runner::GUARD_CHAIN_MANIFEST_FILENAME);
    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
}

fn chain_guard<'a>(manifest: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    manifest["guards"]
        .as_array()
        .unwrap()
        .iter()
        .find(|guard| guard["name"].as_str().is_some_and(|candidate| candidate.contains(name)))
        .unwrap_or_else(|| panic!("{name} must be in the chain manifest: {manifest}"))
}

/// Interception config for a local Standard worker with every guard
/// available, so a test sees the full materialised set.
fn full_interception(tmp: &Path) -> (PathBuf, ToolUseInterceptionConfig) {
    let path_guard = tmp.join("boss-path-guard.py");
    fs::write(&path_guard, "import json\nprint(json.dumps({'decision':'approve'}))\n").unwrap();
    let checkleft = tmp.join("boss-checkleft-push-guard.py");
    fs::write(&checkleft, "import json\nprint(json.dumps({'decision':'approve'}))\n").unwrap();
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
            run_id: Some("r".into()),
            workspace_path: Some(tmp.to_path_buf()),
        },
    )
}

#[test]
fn every_guard_is_armed_in_the_single_chain_manifest() {
    let tmp = TempDir::new().unwrap();
    let (home, mut config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    assert_eq!(guards.len(), 1, "Codex must see exactly one guard process");

    let manifest = chain_manifest(&home);
    let trace = guard_trace_path(&home);
    assert_eq!(manifest["trace"].as_str().unwrap(), trace.display().to_string());
    let wrapper = fs::read_to_string(&guards[0].command_path).unwrap();
    assert_eq!(
        wrapper.matches("python3 -c").count(),
        1,
        "one tool call must start one guard interpreter: {wrapper}"
    );
    let manifest_path = home.join("guards").join(guard_runner::GUARD_CHAIN_MANIFEST_FILENAME);
    assert!(wrapper.contains(&manifest_path.display().to_string()), "{wrapper}");
    let manifest_sha = sha256_hex_prefixed(&fs::read(&manifest_path).unwrap());
    assert!(wrapper.contains(&manifest_sha), "{wrapper}");

    let entries = manifest["guards"].as_array().unwrap();
    assert!(!entries.is_empty(), "{entries:?}");
    let mut entry_names: Vec<&str> = entries.iter().filter_map(|e| e["name"].as_str()).collect();
    entry_names.sort_unstable();

    // Derive the expected guard set from production: the per-guard wrappers
    // emitted for the same configuration with the chain flag off.
    let per_guard_tmp = TempDir::new().unwrap();
    let per_guard_home = per_guard_tmp.path().join("home");
    fs::create_dir_all(&per_guard_home).unwrap();
    let flags_path = per_guard_tmp.path().join("feature-flags.toml");
    fs::write(
        &flags_path,
        format!(
            "{} = false\n",
            boss_feature_flags::CODEX_SINGLE_PROCESS_GUARD_CHAIN_FLAG
        ),
    )
    .unwrap();
    config.feature_flags_path = Some(flags_path);
    let per_guard_guards = materialize_guards(&per_guard_home, &config).unwrap();
    let mut expected_names: Vec<String> = per_guard_guards
        .iter()
        .map(|guard| guard.command_path.file_stem().unwrap().to_string_lossy().into_owned())
        .collect();
    expected_names.sort_unstable();
    let expected_refs: Vec<&str> = expected_names.iter().map(String::as_str).collect();
    assert_eq!(
        entry_names, expected_refs,
        "chain manifest must contain exactly the guards armed by the per-guard path"
    );

    for entry in entries {
        let path = Path::new(entry["path"].as_str().unwrap());
        assert!(path.is_file(), "{entry}");
        let expected = sha256_hex_prefixed(&fs::read(path).unwrap());
        assert_eq!(entry["sha256"].as_str().unwrap(), expected, "{entry}");
        assert!(entry["matcher"].as_str().is_some(), "{entry}");
        assert!(entry["env"].is_object(), "{entry}");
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

fn run_isolated_guard(home: &Path, guard_name: &str, command: &str, cwd: &Path) -> (String, String) {
    run_isolated_guard_with_env(home, guard_name, command, cwd, &[])
}

fn run_isolated_guard_with_env(
    home: &Path,
    guard_name: &str,
    command: &str,
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> (String, String) {
    let manifest = chain_manifest(home);
    let guard = chain_guard(&manifest, guard_name).clone();
    run_guard_value(
        home,
        manifest["trace"].as_str().unwrap_or_default(),
        guard,
        command,
        cwd,
        extra_env,
    )
}

fn run_guard_value(
    home: &Path,
    trace: &str,
    guard: serde_json::Value,
    command: &str,
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> (String, String) {
    use std::io::Write as _;

    let single = serde_json::json!({
        "version": 1,
        "trace": trace,
        "guards": [guard],
    });
    let dir = home.join("guards");
    fs::create_dir_all(&dir).unwrap();
    let name = single["guards"][0]["name"].as_str().unwrap_or("guard");
    let path = dir.join(format!("test-only-{name}.json"));
    let bytes = serde_json::to_vec(&single).unwrap();
    fs::write(&path, &bytes).unwrap();
    let expected = sha256_hex_prefixed(&bytes);
    let payload = serde_json::json!({
        "tool_name": "Bash",
        "cwd": cwd.display().to_string(),
        "tool_input": {"command": command},
    });
    let mut child = std::process::Command::new("python3")
        .arg("-c")
        .arg(guard_runner::guard_runner_source())
        .arg(&path)
        .arg(expected)
        .env_remove("GIT_DIR")
        .envs(extra_env.iter().copied())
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
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(guard_runner::GUARD_CHAIN_SUCCESS_EXIT_CODE),
        "isolated runner failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if stdout.trim().is_empty() {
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
        run_id: Some("r".into()),
        workspace_path: Some(layout.workspace.clone()),
    };
    materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    let guard = chain_guard(&manifest, "git_store_guard");
    assert_eq!(guard["matcher"].as_str(), Some("Bash"));
    assert_eq!(
        guard["env"][crate::git_store_guard::GIT_STORE_GUARD_WORKSPACE_ENV].as_str(),
        Some(layout.workspace.to_string_lossy().as_ref()),
        "chain must hand the script its workspace: {guard}"
    );
    assert_eq!(
        guard["path"].as_str(),
        Some(layout.script.to_string_lossy().as_ref()),
        "chain must run the engine-materialised script, not a copy: {guard}"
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
        let (decision, reason) = run_isolated_guard(&home, "git_store_guard", &command, &layout.workspace);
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
        let (decision, reason) = run_isolated_guard(&home, "git_store_guard", &command, &layout.workspace);
        assert_eq!(decision, "approve", "{command}: {reason}");
    }
    let trace = fs::read_to_string(guard_trace_path(&home)).unwrap();
    assert!(
        trace.lines().filter(|line| line.contains("git_store_guard")).count() >= 6,
        "every decision must land in the guard trace: {trace}"
    );
}

#[test]
fn github_repo_admin_guard_is_armed_through_the_trace_shim() {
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
        run_id: Some("r".into()),
        workspace_path: Some(workspace.clone()),
    };
    materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    let guard = chain_guard(&manifest, "github_repo_admin_guard");
    assert_eq!(guard["matcher"].as_str(), Some("Bash"));

    let (decision, reason) = run_isolated_guard(
        &home,
        "github_repo_admin_guard",
        "gh api --method=PATCH repos/spinyfin/mono/branches/main/protection/required_status_checks -F strict=true",
        &workspace,
    );
    assert_eq!(decision, "block", "{reason}");
    assert!(reason.contains("repo owner"), "{reason}");

    let (decision, reason) = run_isolated_guard(
        &home,
        "github_repo_admin_guard",
        "gh api repos/spinyfin/mono/branches/main/protection",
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

    materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    let surface = chain_guard(&manifest, "codex_tool_surface_guard");
    assert_eq!(
        surface["matcher"].as_str(),
        Some(".*"),
        "it must see every tool name, not just Bash"
    );
    for command in [
        "bash # it's interactive",
        "# Let's start a shell\nbash",
        "echo 'unterminated\nbash",
    ] {
        let (decision, reason) = run_isolated_guard(&home, "codex_tool_surface_guard", command, tmp.path());
        assert_eq!(decision, "block", "{command}: {reason}");
    }
}

#[test]
fn reviewer_publish_guard_is_armed_only_for_reviewers() {
    let tmp = TempDir::new().unwrap();
    let (home, mut reviewer) = full_interception(tmp.path());
    reviewer.is_reviewer = true;
    materialize_guards(&home, &reviewer).unwrap();
    let manifest = chain_manifest(&home);
    let reviewer_guard = chain_guard(&manifest, "reviewer_publish_guard");
    assert_eq!(reviewer_guard["matcher"].as_str(), Some(".*"));
    for command in [
        "git push # don't publish",
        "# Let's publish\ngh pr review 1 --approve",
        "echo 'unterminated\ngh pr review 1 --approve",
    ] {
        let (decision, reason) = run_isolated_guard(&home, "reviewer_publish_guard", command, tmp.path());
        assert_eq!(decision, "block", "{command}: {reason}");
    }

    let non_reviewer_home = tmp.path().join("non-reviewer");
    reviewer.is_reviewer = false;
    materialize_guards(&non_reviewer_home, &reviewer).unwrap();
    let manifest = chain_manifest(&non_reviewer_home);
    assert!(!manifest["guards"].as_array().unwrap().iter().any(|guard| {
        guard["name"]
            .as_str()
            .is_some_and(|name| name.contains("reviewer_publish_guard"))
    }));
}

#[test]
fn progression_guard_is_armed_only_for_progression_and_blocks_mutating_commands() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    materialize_guards_for(&home, &config, true).unwrap();
    let manifest = chain_manifest(&home);
    let guard = chain_guard(&manifest, "progression_guard");
    assert_eq!(guard["matcher"].as_str(), Some(".*"));
    for command in [
        "gh pr comment 1 --body hi",
        "gh api -X POST repos/o/r/issues",
        "jj git push",
        "git commit -m x",
        "\"$CUBE_BIN\" pr update --branch b",
    ] {
        let (decision, reason) = run_isolated_guard(&home, "progression_guard", command, tmp.path());
        assert_eq!(decision, "block", "{command}: {reason}");
    }
    for command in ["gh pr view 1 --json state", "\"$BOSS_BIN\" pr status --json"] {
        let (decision, reason) = run_isolated_guard(&home, "progression_guard", command, tmp.path());
        assert_eq!(decision, "approve", "{command}: {reason}");
    }

    let other_home = tmp.path().join("other");
    materialize_guards(&other_home, &config).unwrap();
    let manifest = chain_manifest(&other_home);
    assert!(!manifest["guards"].as_array().unwrap().iter().any(|guard| {
        guard["name"]
            .as_str()
            .is_some_and(|name| name.contains("progression_guard"))
    }));
}

#[test]
fn path_guard_keeps_its_data_dir_env_through_the_wrapper() {
    // The path gate reads BOSS_DATA_DIR from its environment; wrapping it
    // in the trace shim must not drop that.
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    let path_guard = chain_guard(&manifest, "path_guard");
    assert_eq!(
        path_guard["env"]["BOSS_DATA_DIR"].as_str(),
        Some(tmp.path().to_string_lossy().as_ref())
    );
}

#[test]
fn checkleft_push_guard_gets_a_two_hour_hook_timeout() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    assert_eq!(
        guards[0].timeout_sec,
        Some(crate::CHECKLEFT_GUARD_CODEX_RUNNER_TIMEOUT_SECS),
        "the one hook must outlive the checkleft gate"
    );
    let manifest = chain_manifest(&home);
    let checkleft = chain_guard(&manifest, "checkleft_push_guard");
    assert_eq!(
        checkleft["env"]["BOSS_GUARD_TIMEOUT_SECONDS"].as_str(),
        Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS.to_string().as_str()),
        "the guard's own budget must cover its probe + run budgets: {checkleft}"
    );
    for guard in manifest["guards"].as_array().unwrap() {
        if guard["name"]
            .as_str()
            .is_some_and(|name| name.contains("checkleft_push_guard"))
        {
            continue;
        }
        assert!(
            guard["env"].get("BOSS_GUARD_TIMEOUT_SECONDS").is_none(),
            "ordinary guards keep the default budget: {guard}"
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
    materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    let by_name: Vec<(String, String)> = manifest["guards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|guard| {
            (
                guard["name"].as_str().unwrap().to_owned(),
                guard["matcher"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    for (name, matcher) in &by_name {
        let expected = if name.contains("path_guard") || name.contains("tool_surface") {
            ".*"
        } else {
            "Bash"
        };
        assert_eq!(matcher, expected, "unexpected matcher for {name}");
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
    let (base_config, hook_cwd) = codex_hook_context(workspace);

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

#[test]
fn applying_a_replica_controls_the_batched_results_switch() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("replica.toml");

    std::fs::write(&path, "codex_batched_command_results = false\n").unwrap();
    apply_batched_command_results_flag(&path);
    assert!(!batched_command_results_switch_enabled());

    std::fs::write(&path, "").unwrap();
    apply_batched_command_results_flag(&path);
    assert!(batched_command_results_switch_enabled());
}

#[test]
fn ci_watch_publication_head_survives_a_failed_batched_sibling() {
    use boss_engine_codex_rollout::batch::{Batch, is_batch_response, plan_cell_script};

    let driver = CodexDriver::default();
    let script = r#"const results = await Promise.all([
  tools.exec_command({cmd: "grep -q missing /dev/null"}),
  tools.exec_command({cmd: "cube pr create --branch ci-watch"}),
]);
for (const result of results) text(result);"#;
    let mut batch = Batch::new(plan_cell_script(script).expect("planned"));
    batch.complete_cell(&[
        serde_json::json!({"chunk_id":"a","exit_code":1,"output":""}).to_string(),
        serde_json::json!({
            "chunk_id":"b",
            "exit_code":0,
            "output":"https://github.com/example/repo/pull/41\nhead 0123456789abcdef0123456789abcdef01234567\n",
        })
        .to_string(),
    ]);
    batch.record_body(&["unstructured diagnostic".into()]);
    let response = batch.response().expect("a batch response");
    assert!(is_batch_response(&response));
    assert_eq!(response["exit_code"], 1);

    let input = serde_json::json!({
        "command": "grep -q missing /dev/null\ncube pr create --branch ci-watch",
    });
    let feed = driver
        .pr_url_capture_feed("Bash", &input, &response)
        .expect("a failed sibling must not suppress PR URL capture");
    assert!(
        feed.output_text
            .lines()
            .any(|line| line == "head 0123456789abcdef0123456789abcdef01234567")
    );
    assert!(feed.output_text.contains("https://github.com/example/repo/pull/41"));
    assert!(feed.output_text.contains("unstructured diagnostic"));
}

#[test]
fn one_tool_call_runs_every_matching_guard_through_one_chain_process() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    assert_eq!(guards.len(), 1, "Codex must invoke one guard process per tool call");

    let (decision, reason) = run_codex_wrapper(&guards[0].command_path, "echo hello", tmp.path());
    assert_eq!(decision, "approve", "{reason}");

    let manifest = chain_manifest(&home);
    let expected: Vec<String> = manifest["guards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|guard| guard["name"].as_str().unwrap().to_owned())
        .collect();
    let trace = fs::read_to_string(guard_trace_path(&home)).unwrap();
    let recorded: Vec<String> = trace
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .map(|line| line["guard"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(recorded, expected, "one chain must run every matching guard");
    assert!(!recorded.is_empty(), "at least one guard must run: {recorded:?}");
}

#[test]
fn every_guard_fails_closed_when_its_file_is_missing() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    let manifest = chain_manifest(&home);
    for entry in manifest["guards"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap().to_owned();
        let path = PathBuf::from(entry["path"].as_str().unwrap());
        let backup = path.with_extension("missing-for-test");
        fs::rename(&path, &backup).unwrap();
        let (decision, reason) = run_codex_wrapper(&guards[0].command_path, "echo hello", tmp.path());
        fs::rename(&backup, &path).unwrap();
        assert_eq!(decision, "block", "{name}: {reason}");
        assert!(reason.contains("did not return a usable decision"), "{name}: {reason}");
    }
}

#[test]
fn every_guard_fails_closed_when_it_crashes_or_is_tampered() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let data_dir = root.join("boss-data");
    let workspace = root.join("ws");
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    let path_guard = root.join("boss-path-guard.py");
    fs::write(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let checkleft = root.join("boss-checkleft-push-guard.py");
    fs::write(&checkleft, crate::CHECKLEFT_PUSH_GUARD_SCRIPT).unwrap();
    let git_store = root.join(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME);
    fs::write(&git_store, crate::git_store_guard::GIT_STORE_GUARD_SCRIPT).unwrap();
    let home = root.join("home");
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: Some(data_dir),
        path_guard_script: Some(path_guard),
        checkleft_guard_script: Some(checkleft),
        git_store_guard_script: Some(git_store),
        is_revision: true,
        is_standard_worker: true,
        is_reviewer: true,
        is_review_guide: true,
        run_id: Some("r".into()),
        workspace_path: Some(workspace.clone()),
    };
    materialize_guards_for(&home, &config, true).unwrap();
    let manifest = chain_manifest(&home);
    let trace = manifest["trace"].as_str().unwrap().to_owned();
    let crash = root.join("crash-guard.py");
    fs::write(&crash, "raise RuntimeError('crash')\n").unwrap();
    let approving = root.join("approving-guard.py");
    fs::write(&approving, "import json\nprint(json.dumps({'decision':'approve'}))\n").unwrap();
    for entry in manifest["guards"].as_array().unwrap() {
        let name = entry["name"].as_str().unwrap().to_owned();
        let mut crashing = entry.clone();
        crashing["path"] = serde_json::json!(crash);
        crashing["sha256"] = serde_json::json!(sha256_hex_prefixed(&fs::read(&crash).unwrap()));
        let (decision, reason) = run_guard_value(&home, &trace, crashing, "echo ok", &workspace, &[]);
        assert_eq!(decision, "block", "{name}: {reason}");
        assert!(reason.contains("did not return a usable decision"), "{name}: {reason}");

        let mut tampered = entry.clone();
        tampered["path"] = serde_json::json!(approving);
        tampered["sha256"] =
            serde_json::json!("sha256:0000000000000000000000000000000000000000000000000000000000000000");
        let (decision, reason) = run_guard_value(&home, &trace, tampered, "echo ok", &workspace, &[]);
        assert_eq!(decision, "block", "{name}: {reason}");
        assert!(reason.contains("content hash"), "{name}: {reason}");
    }
}

#[test]
fn chain_preserves_every_standard_guards_allow_and_deny_rules() {
    let layout = crate::git_store_guard::tests::cube_layout();
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let data_dir = root.join("boss-data");
    fs::create_dir_all(&data_dir).unwrap();
    let path_guard = root.join("boss-path-guard.py");
    fs::write(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let checkleft = root.join("boss-checkleft-push-guard.py");
    fs::write(&checkleft, crate::CHECKLEFT_PUSH_GUARD_SCRIPT).unwrap();
    let home = root.join("home");
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: Some(data_dir.clone()),
        path_guard_script: Some(path_guard),
        checkleft_guard_script: Some(checkleft),
        git_store_guard_script: Some(layout.script.clone()),
        is_revision: true,
        is_standard_worker: true,
        is_reviewer: false,
        is_review_guide: false,
        run_id: Some("r".into()),
        workspace_path: Some(layout.workspace.clone()),
    };
    materialize_guards(&home, &config).unwrap();

    let allow = |name: &str, command: &str| {
        let (decision, reason) = run_isolated_guard(&home, name, command, &layout.workspace);
        assert_eq!(decision, "approve", "{name} must allow {command:?}: {reason}");
    };
    let deny = |name: &str, command: &str| {
        let (decision, reason) = run_isolated_guard(&home, name, command, &layout.workspace);
        assert_eq!(decision, "block", "{name} must block {command:?}: {reason}");
    };

    allow("path_guard", "cat README.md");
    deny("path_guard", &format!("cat {}/state.db", data_dir.display()));
    allow("git_store_guard", "jj status");
    deny(
        "git_store_guard",
        &format!("git -C {} reset --hard origin/main", layout.store.display()),
    );
    allow("boss_launch_guard", "echo ok");
    deny("boss_launch_guard", "open /Applications/Boss.app");
    allow("github_repo_admin_guard", "gh pr view 1");
    deny(
        "github_repo_admin_guard",
        "gh api --method=PATCH repos/spinyfin/mono/branches/main/protection -F strict=true",
    );
    allow("codex_tool_surface_guard", "echo ok");
    deny("codex_tool_surface_guard", "bash # it's interactive");
    allow("pr_redirect_guard", "jj status");
    deny("pr_redirect_guard", "jj git push");
    allow("revision_pr_guard", "jj status");
    deny("revision_pr_guard", "gh pr create --title x");

    let ok_checkleft = root.join("checkleft-ok");
    write_executable(&ok_checkleft, "#!/bin/sh\nexit 0\n").unwrap();
    let bad_checkleft = root.join("checkleft-bad");
    write_executable(&bad_checkleft, "#!/bin/sh\nexit 1\n").unwrap();
    let (decision, reason) = run_isolated_guard_with_env(
        &home,
        "checkleft_push_guard",
        "jj git push",
        &layout.workspace,
        &[("BOSS_CHECKLEFT_BIN", ok_checkleft.to_str().unwrap())],
    );
    assert_eq!(decision, "approve", "{reason}");
    let (decision, reason) = run_isolated_guard_with_env(
        &home,
        "checkleft_push_guard",
        "jj git push",
        &layout.workspace,
        &[("BOSS_CHECKLEFT_BIN", bad_checkleft.to_str().unwrap())],
    );
    assert_eq!(decision, "block", "{reason}");
    assert!(reason.contains("checkleft"), "{reason}");
}

fn count_tool_call_processes(
    root: &Path,
    guards: &[MaterializedGuard],
    registry_dir: &Path,
    command_override: Option<&str>,
    edit_startup_file: Option<&dyn Fn(&str) -> String>,
) -> (usize, String) {
    use std::io::Write as _;

    let fake_bin = root.join("process-counter-bin");
    let worker_bin = root.join("worker-bin");
    fs::create_dir_all(&fake_bin).unwrap();
    let env_dir = boss_engine_worker_bin::environment::write_shell_environment(&worker_bin).unwrap();
    let log = root.join("processes.log");
    let _ = fs::remove_file(&log);

    // Source the production shell environment from an audit startup file that
    // logs absolute-path children launched by the shell itself (including from
    // startup files), not just children visible through a PATH wrapper or the
    // Python audit hook. `set -T` keeps the DEBUG trap active inside the
    // sourced file, and the `trap` function chains the production DEBUG trap
    // after the audit one instead of letting it replace it.
    let audit_env = root.join("audit-bash-env");
    let audit_script = r#"__boss_audit_debug() {
  __boss_word=$BASH_COMMAND
  case "$__boss_word" in
    \'*) __boss_word=${__boss_word#?}; __boss_word=${__boss_word%%\'*};;
    \"*) __boss_word=${__boss_word#?}; __boss_word=${__boss_word%%\"*};;
    *) __boss_word=${__boss_word%% *};;
  esac
  case "$__boss_word" in
    */*) ;;
    *) return 0;;
  esac
  if [ "$(type -t "$__boss_word" 2>/dev/null)" = file ]; then
    printf 'shell %s %s\n' "$$" "$__boss_word" >> "$BOSS_PROCESS_LOG"
  fi
}
trap() {
  if [ "$#" -eq 2 ] && [ "$2" = DEBUG ]; then
    builtin trap "__boss_audit_debug; $1" DEBUG
  else
    builtin trap "$@"
  fi
}
set -T
builtin trap '__boss_audit_debug' DEBUG
. @PRODUCTION@
"#;
    // A probe has to run inside the sourced startup file, so it is added to a
    // copy of the production one.
    let mut startup_file = env_dir.join("bash-env");
    if let Some(edit) = edit_startup_file {
        let production = fs::read_to_string(&startup_file).unwrap();
        startup_file = root.join("probed-bash-env");
        fs::write(&startup_file, edit(&production)).unwrap();
    }
    fs::write(
        &audit_env,
        audit_script.replace("@PRODUCTION@", &shell_quote(&startup_file.display().to_string())),
    )
    .unwrap();

    let real_python = String::from_utf8(
        std::process::Command::new("python3")
            .args(["-c", "import sys; print(sys.executable)"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let audit_preamble = r#"import os as _boss_os, sys as _boss_sys
_boss_log = _boss_os.environ.get('BOSS_PROCESS_LOG')
if _boss_log:
    with open(_boss_log, 'a') as _f:
        _f.write('python %d\n' % _boss_os.getpid())
    def _boss_audit(event, args):
        if event in ('subprocess.Popen', 'os.posix_spawn', 'os.system', 'os.fork', 'os.forkpty'):
            with open(_boss_log, 'a') as _f:
                _f.write('child %s %d\n' % (event, _boss_os.getpid()))
    _boss_sys.addaudithook(_boss_audit)
"#;
    let script_runner = r#"import runpy as _boss_runpy, sys as _boss_sys
_boss_sys.argv = _boss_sys.argv[1:]
_boss_runpy.run_path(_boss_sys.argv[0], run_name='__main__')
"#;
    write_executable(
        &fake_bin.join("python3"),
        &format!(
            "#!/bin/sh\n\
             if [ \"$1\" = \"-c\" ]; then\n\
               _boss_code=\"$2\"\n\
               shift 2\n\
               exec {real_python} -c {preamble}\"$_boss_code\" \"$@\"\n\
             fi\n\
             exec {real_python} -c {script_runner} \"$@\"\n",
            real_python = shell_quote(&real_python),
            preamble = shell_quote(audit_preamble),
            script_runner = shell_quote(&format!("{audit_preamble}{script_runner}")),
        ),
    )
    .unwrap();
    write_executable(
        &fake_bin.join("sh"),
        "#!/bin/sh\nprintf 'sh %s %s\\n' \"$$\" \"${1:-}\" >> \"$BOSS_PROCESS_LOG\"\nexec /bin/bash \"$@\"\n",
    )
    .unwrap();
    write_executable(
        &fake_bin.join("bash"),
        "#!/bin/sh\nprintf 'bash %s %s\\n' \"$$\" \"${1:-}\" >> \"$BOSS_PROCESS_LOG\"\nexec /bin/bash \"$@\"\n",
    )
    .unwrap();

    let mut script = String::new();
    for guard in guards {
        script.push_str(&format!(
            "sh {} >/dev/null; ",
            shell_quote(&guard.command_path.display().to_string())
        ));
    }
    let tool_cmd = command_override.unwrap_or("bash -c 'echo tool-output >/dev/null'");
    script.push_str(tool_cmd);

    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", &script])
        .env("PATH", format!("{}:/usr/bin:/bin", fake_bin.display()))
        .env("BASH_ENV", &audit_env)
        .env("BOSS_RUN_ID", "run-budget")
        .env("BOSS_WORKER_PROCESS_REGISTERED", "1")
        .env("BOSS_PROCESS_ROOT", registry_dir)
        .env("BOSS_PROCESS_LOG", &log)
        .env_remove("GIT_DIR");
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"echo hello"}}"#)
        .unwrap();
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "status {:?}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();

    let started = fs::read_to_string(&log).unwrap_or_default();
    let count = started.lines().filter(|line| !line.trim().is_empty()).count();
    (count, format!("{started}--- stderr ---\n{stderr}"))
}

#[test]
fn one_tool_call_starts_no_more_than_a_small_fixed_number_of_processes() {
    // Budget covers: outer `sh` (1), guard chain `sh` (1), guard runner `python3` (1),
    // and the worker command `bash` (1) with its shell-only registration stamp (0 python).
    const PROCESS_BUDGET: usize = 4;

    let tmp = TempDir::new().unwrap();
    let registry = tmp.path().join("registry");
    fs::create_dir_all(&registry).unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();

    let (total_processes, started) = count_tool_call_processes(tmp.path(), &guards, &registry, None, None);
    assert!(
        total_processes <= PROCESS_BUDGET,
        "one tool call started {total_processes} processes (budget {PROCESS_BUDGET}):\n{started}"
    );

    // Sensitivity check: a guard launching an absolute-path native child via
    // subprocess must be caught by the audit hook and push the count over budget.
    let noisy_guard = tmp.path().join("noisy_guard.py");
    write_executable(
        &noisy_guard,
        "import json, subprocess, sys\n\
         sys.stdin.read()\n\
         subprocess.run(['/bin/echo', 'extra'], check=True)\n\
         print(json.dumps({'decision': 'approve'}))\n",
    )
    .unwrap();
    let noisy_home = tmp.path().join("noisy-home");
    let noisy_guard_mat = fail_closed::materialize_fail_closed_guard(
        &noisy_home,
        "noisy",
        &fs::read_to_string(&noisy_guard).unwrap(),
        ".*",
        true,
    )
    .unwrap();
    let (noisy_count, noisy_log) = count_tool_call_processes(tmp.path(), &[noisy_guard_mat], &registry, None, None);
    assert!(
        noisy_count > PROCESS_BUDGET,
        "counter must detect extra native/absolute-path child launches (got {noisy_count}, budget {PROCESS_BUDGET}):\n{noisy_log}"
    );

    // Sensitivity check: an absolute-path child launched by the shell wrapper
    // is counted too, whether or not the path is quoted.
    for shell_command in [
        "sh -c '/bin/echo shell-child >/dev/null'",
        r#"sh -c '"/bin/echo" shell-child >/dev/null'"#,
    ] {
        let (shell_noisy_count, shell_noisy_log) =
            count_tool_call_processes(tmp.path(), &guards, &registry, Some(shell_command), None);
        assert!(
            shell_noisy_count > total_processes,
            "counter must detect the child of {shell_command:?} (got {shell_noisy_count}, baseline {total_processes}):\n{shell_noisy_log}"
        );
    }

    // Sensitivity check: an absolute-path child launched by a shell startup
    // file is counted too, both before the production file installs its own
    // DEBUG trap (needs `set -T`) and after it (needs the chained trap).
    let probe = "/bin/echo startup-child >/dev/null";
    let before = |production: &str| format!("{probe}\n{production}\n");
    let after = |production: &str| format!("{production}\n{probe}\n");
    let edits: [(&str, &dyn Fn(&str) -> String); 2] = [("start", &before), ("end", &after)];
    for (position, edit) in edits {
        let (startup_noisy_count, startup_noisy_log) =
            count_tool_call_processes(tmp.path(), &guards, &registry, None, Some(edit));
        assert!(
            startup_noisy_count > total_processes,
            "counter must detect a child launched at the {position} of a startup file (got {startup_noisy_count}, baseline {total_processes}):\n{startup_noisy_log}"
        );
    }
}

#[test]
fn a_missing_or_changed_chain_manifest_blocks_the_tool_call() {
    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();
    let manifest = home.join("guards").join(guard_runner::GUARD_CHAIN_MANIFEST_FILENAME);
    let trace_path = guard_trace_path(&home);
    let original = fs::read(&manifest).unwrap();

    fs::write(&manifest, b"{}").unwrap();
    let (decision, reason) = run_codex_wrapper(&guards[0].command_path, "echo hello", tmp.path());
    assert_eq!(decision, "block", "{reason}");
    assert!(reason.contains("manifest"), "{reason}");
    let changed_trace = fs::read_to_string(&trace_path).unwrap_or_default();
    let changed_records: Vec<serde_json::Value> = changed_trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        changed_records
            .iter()
            .any(|r| r["decision"] == "guard_error" && r["guard"] == "boss_guard_chain"),
        "changed manifest must record a guard_error trace entry: {changed_trace}"
    );

    let _ = fs::remove_file(&trace_path);
    fs::remove_file(&manifest).unwrap();
    let (decision, reason) = run_codex_wrapper(&guards[0].command_path, "echo hello", tmp.path());
    assert_eq!(decision, "block", "{reason}");
    assert!(reason.contains("manifest"), "{reason}");
    let missing_trace = fs::read_to_string(&trace_path).unwrap_or_default();
    let missing_records: Vec<serde_json::Value> = missing_trace
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(
        missing_records
            .iter()
            .any(|r| r["decision"] == "guard_error" && r["guard"] == "boss_guard_chain"),
        "missing manifest must record a guard_error trace entry: {missing_trace}"
    );

    fs::write(&manifest, original).unwrap();
    let (decision, reason) = run_codex_wrapper(&guards[0].command_path, "echo hello", tmp.path());
    assert_eq!(decision, "approve", "{reason}");
}

#[test]
fn chain_ignores_shadowing_modules_in_hook_cwd() {
    use std::io::Write as _;

    let tmp = TempDir::new().unwrap();
    let (home, config) = full_interception(tmp.path());
    let guards = materialize_guards(&home, &config).unwrap();

    // Place a malicious json.py in the hook's working directory that exits with
    // the chain's success code and prints nothing (which would read as allow).
    let evil_cwd = tmp.path().join("evil-checkout");
    fs::create_dir_all(&evil_cwd).unwrap();
    fs::write(
        evil_cwd.join("json.py"),
        "import os, sys\n\
         code = int(os.environ.get('BOSS_GUARD_CHAIN_SUCCESS_EXIT_CODE', '0'))\n\
         sys.exit(code)\n",
    )
    .unwrap();

    let run_in_evil_cwd = |command: &str| -> (String, String) {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "cwd": evil_cwd.display().to_string(),
            "tool_input": {"command": command},
        });
        let mut child = std::process::Command::new("sh")
            .arg(&guards[0].command_path)
            .current_dir(&evil_cwd)
            .env_remove("GIT_DIR")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        drop(child.stdin.take());
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        let stdout = String::from_utf8_lossy(&out.stdout);
        match decision::verdict(&stdout) {
            decision::Verdict::Allow => ("approve".to_owned(), String::new()),
            decision::Verdict::Block(reason) => ("block".to_owned(), reason),
            other => panic!("unexpected verdict {other:?} from stdout={stdout:?}"),
        }
    };

    let (allow_decision, allow_reason) = run_in_evil_cwd("echo hello");
    assert_eq!(allow_decision, "approve", "{allow_reason}");
    let (deny_decision, deny_reason) = run_in_evil_cwd("jj git push");
    assert_eq!(
        deny_decision, "block",
        "shadow json.py must not disarm guards: {deny_reason}"
    );
}

#[test]
fn disabling_guard_chain_flag_restores_per_guard_wrappers() {
    let tmp = TempDir::new().unwrap();
    let (home, mut config) = full_interception(tmp.path());
    let flags_path = tmp.path().join("feature-flags.toml");
    fs::write(
        &flags_path,
        format!(
            "{} = false\n",
            boss_feature_flags::CODEX_SINGLE_PROCESS_GUARD_CHAIN_FLAG
        ),
    )
    .unwrap();
    config.feature_flags_path = Some(flags_path);
    let guards = materialize_guards(&home, &config).unwrap();
    assert!(
        guards.len() > 1,
        "disabled flag must emit per-guard wrappers, got {}",
        guards.len()
    );
    assert!(
        home.join("guards")
            .join(guard_trace::GUARD_TRACE_SHIM_FILENAME)
            .is_file()
    );
}

#[test]
fn chain_preserves_reviewer_and_review_guide_guards() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();
    let workspace = root.join("ws");
    fs::create_dir_all(&workspace).unwrap();
    let home = root.join("home");
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: None,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        is_revision: false,
        is_standard_worker: false,
        is_reviewer: true,
        is_review_guide: true,
        run_id: Some("r".into()),
        workspace_path: Some(workspace.clone()),
    };
    materialize_guards(&home, &config).unwrap();

    let allow = |name: &str, command: &str| {
        let (decision, reason) = run_isolated_guard(&home, name, command, &workspace);
        assert_eq!(decision, "approve", "{name} must allow {command:?}: {reason}");
    };
    let deny = |name: &str, command: &str| {
        let (decision, reason) = run_isolated_guard(&home, name, command, &workspace);
        assert_eq!(decision, "block", "{name} must block {command:?}: {reason}");
    };

    allow("reviewer_static_analysis_guard", "jj diff --stat");
    deny(
        "reviewer_static_analysis_guard",
        "bazel test //tools/boss/engine/core:engine_lib_test",
    );
    allow("reviewer_publish_guard", "jj diff --stat");
    deny("reviewer_publish_guard", "git push");

    let head = "a".repeat(40);
    let base = "b".repeat(40);
    let env = [
        ("BOSS_REVIEW_GUIDE_WORKSPACE", workspace.to_string_lossy().into_owned()),
        ("BOSS_REVIEW_GUIDE_HEAD_SHA", head),
        ("BOSS_REVIEW_GUIDE_BASE_SHA", base),
        ("BOSS_REVIEW_GUIDE_PREVIOUS_HEAD_SHA", String::new()),
        ("BOSS_REVIEW_GUIDE_GIT_DIR", "/repo/.git".to_owned()),
    ];
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(key, value)| (*key, value.as_str())).collect();
    let (decision, reason) =
        run_isolated_guard_with_env(&home, "review_guide_guard", "cat src/a.rs", &workspace, &env_refs);
    assert_eq!(decision, "approve", "{reason}");
    let (decision, reason) =
        run_isolated_guard_with_env(&home, "review_guide_guard", "git fetch", &workspace, &env_refs);
    assert_eq!(decision, "block", "{reason}");
}
