use super::*;

fn spawn_request(model: &str) -> SpawnRequest<'_> {
    SpawnRequest {
        model,
        effort: None,
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: None,
    }
}

#[test]
fn spawn_invocation_uses_descriptor_paths() {
    let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    let expected_cat = format!("python3 -I {}/initial-prompt.py", CLAUDE_DESCRIPTOR.config_dir);
    assert!(
        plan.command.contains(&expected_cat),
        "spawn invocation must read from descriptor paths; got: {}",
        plan.command,
    );
}

#[test]
fn spawn_invocation_unsets_anthropic_api_key() {
    // Claude must authenticate via OAuth credentials, not a stray
    // ANTHROPIC_API_KEY inherited from the worker pane's shell profile.
    let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    assert_eq!(
        plan.env,
        std::iter::once(EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned()))
            .chain(noninteractive::spawn_env())
            .collect::<Vec<_>>(),
        "spawn plan must unset ANTHROPIC_API_KEY; got: {:?}",
        plan.env,
    );
}

#[test]
fn spawn_invocation_disallows_ask_user_question() {
    // `AskUserQuestion` opens a mid-turn interactive prompt with no Stop
    // boundary, so it is not gated by --permission-mode or the
    // settings-file deny rules (see the comment at the call site in
    // spawn_invocation). --disallowedTools is the only lever that
    // removes it from the worker's tool surface — verified present
    // regardless of which --permission-mode branch this spawn takes.
    // Equals form is required: the CLI flag is variadic and a
    // space-separated value would consume a following positional as
    // another tool name. The next token after the flag must still be
    // another option, not the prompt.
    const FLAG: &str = "--disallowedTools=AskUserQuestion,EnterPlanMode,ExitPlanMode";
    for model in ["sonnet", "opus"] {
        let cmd = ClaudeDriver.spawn_invocation(spawn_request(model)).command;
        let Some((_, rest)) = cmd.split_once(FLAG) else {
            panic!("worker spawn for model {model:?} must disallow AskUserQuestion; got: {cmd}");
        };
        let after = rest.trim_start();
        assert!(
            after.starts_with("--"),
            "disallowedTools must be followed by another option, not a positional; got: {cmd}",
        );
    }
}

#[test]
fn spawn_invocation_always_passes_autocompact_with_no_flag() {
    let plan = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    assert!(
        plan.command.contains("--autocompact 200k"),
        "Claude spawn must pass --autocompact 200k with no experiment flag; got: {}",
        plan.command
    );
    assert_eq!(
        ClaudeDriver
            .spawn_invocation_with_options(spawn_request("sonnet"), &LaunchOptions::default())
            .command,
        plan.command,
        "default launch options must match spawn_invocation, including auto-compact",
    );
    assert!(
        !plan.command.contains("worker_autocompact"),
        "spawn line must not mention the retired experiment key; got: {}",
        plan.command
    );
}

#[test]
fn spawn_invocation_with_lean_environment_adds_lean_flags_and_preserves_settings() {
    let settings = PathBuf::from("/tmp/boss-worker-settings/worker-lean.json");
    let req = SpawnRequest {
        model: "sonnet",
        effort: Some("high"),
        settings_path: Some(settings.as_path()),
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: None,
    };
    let control = ClaudeDriver.spawn_invocation(req);
    assert!(!control.command.contains("--disable-slash-commands"));
    assert!(!control.command.contains("--strict-mcp-config"));
    assert!(!control.command.contains("--setting-sources"));

    let treated = ClaudeDriver.spawn_invocation_with_options(
        req,
        &LaunchOptions {
            lean_environment: true,
            ..LaunchOptions::default()
        },
    );
    assert!(
        treated.command.contains(
            "--disallowedTools=AskUserQuestion,EnterPlanMode,ExitPlanMode,Artifact,Workflow,ScheduleWakeup,SendFeedback,ReportFindings"
        ),
        "lean launch must disallow AskUserQuestion and unused built-in tools; got: {}",
        treated.command
    );
    assert!(treated.command.contains("--disable-slash-commands"));
    assert!(treated.command.contains("--strict-mcp-config"));
    assert!(treated.command.contains("--setting-sources project,local"));
    assert!(
        treated
            .command
            .contains("--settings '/tmp/boss-worker-settings/worker-lean.json'"),
        "lean launch must keep --settings for Boss hooks; got: {}",
        treated.command
    );
    assert!(!treated.command.contains("--bare"));
    assert!(!treated.command.contains("--safe-mode"));
    assert_eq!(treated.env, control.env);

    assert!(
        treated.command.contains("--autocompact 200k"),
        "lean Claude spawn still auto-compacts; got: {}",
        treated.command
    );
}

#[test]
fn ranged_reads_lowers_the_read_output_cap_and_nothing_else() {
    let req = SpawnRequest {
        model: "sonnet",
        effort: Some("high"),
        settings_path: None,
        non_opus_auto_mode: false,
        permission_mode_override: None,
        run_id: None,
    };
    let control = ClaudeDriver.spawn_invocation(req);
    assert_eq!(
        control.env,
        vec![
            EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned()),
            EnvDirective::Set("DISABLE_AUTOUPDATER".to_owned(), "1".to_owned()),
            EnvDirective::Set("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY".to_owned(), "1".to_owned()),
        ]
    );

    let treated = ClaudeDriver.spawn_invocation_with_options(
        req,
        &LaunchOptions {
            ranged_reads: true,
            ..LaunchOptions::default()
        },
    );
    assert_eq!(treated.command, control.command, "the cap is an env var, not a flag");
    assert_eq!(
        treated.env,
        vec![
            EnvDirective::Unset("ANTHROPIC_API_KEY".to_owned()),
            EnvDirective::Set("DISABLE_AUTOUPDATER".to_owned(), "1".to_owned()),
            EnvDirective::Set("CLAUDE_CODE_DISABLE_FEEDBACK_SURVEY".to_owned(), "1".to_owned()),
            EnvDirective::Set("CLAUDE_CODE_FILE_READ_MAX_OUTPUT_TOKENS".to_owned(), "10000".to_owned()),
        ],
    );
}

#[test]
fn permission_mode_override_forces_mode_and_suppresses_skip_permissions() {
    // A non-auto model + non_opus_auto_mode=false would normally spawn with
    // `--dangerously-skip-permissions` (which bypasses the settings
    // allow/deny rules). The override must win and suppress that entirely,
    // so the capability-restricted answer agent always runs deny-by-default.
    let plan = ClaudeDriver.spawn_invocation(SpawnRequest {
        permission_mode_override: Some("dontAsk"),
        ..spawn_request("sonnet")
    });
    let cmd = plan.command;
    assert!(
        cmd.contains("--permission-mode dontAsk"),
        "expected forced dontAsk; got: {cmd}"
    );
    assert!(
        !cmd.contains("--dangerously-skip-permissions"),
        "override must suppress --dangerously-skip-permissions; got: {cmd}",
    );
    assert!(
        !cmd.contains("--permission-mode auto"),
        "override must suppress auto; got: {cmd}"
    );

    // Without an override, the default per-model behaviour is unchanged.
    let default_cmd = ClaudeDriver.spawn_invocation(spawn_request("sonnet")).command;
    assert!(
        default_cmd.contains("--dangerously-skip-permissions"),
        "got: {default_cmd}"
    );
}
