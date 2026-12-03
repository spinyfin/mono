//! The terse worker-output directive on Claude's launch line: it rides
//! `--append-system-prompt` (appended to Claude's own system prompt) and
//! nothing else about the line changes.

use crate::claude::ClaudeDriver;
use crate::{AgentDriver, LaunchOptions, SpawnRequest};
use boss_ssh_transport::shell_quote;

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

/// Free text with the characters a pane shell would otherwise interpret.
const TRICKY_DIRECTIVE: &str = "Do not narrate; it's \"quiet\" time. Use $HOME and `tick` verbatim -m -- \\ end.";

#[test]
fn worker_output_directive_rides_append_system_prompt_and_default_matches_control() {
    let control = ClaudeDriver.spawn_invocation(spawn_request("sonnet"));
    assert!(
        !control.command.contains("--append-system-prompt"),
        "{}",
        control.command
    );
    let treated = ClaudeDriver.spawn_invocation_with_options(
        spawn_request("sonnet"),
        &LaunchOptions {
            worker_output_directive: Some(TRICKY_DIRECTIVE),
            ..LaunchOptions::default()
        },
    );
    let expected = format!(
        "{} --append-system-prompt {}\n",
        control.command.trim_end_matches('\n'),
        shell_quote(TRICKY_DIRECTIVE)
    );
    assert_eq!(treated.command, expected);
    assert_eq!(treated.env, control.env);
    // The shell-quoted value round-trips to the exact directive text.
    let echoed = std::process::Command::new("sh")
        .args(["-c", &format!("printf %s {}", shell_quote(TRICKY_DIRECTIVE))])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(echoed.stdout).unwrap(), TRICKY_DIRECTIVE);
}

#[test]
fn worker_output_directive_composes_with_the_other_launch_options() {
    let treated = ClaudeDriver.spawn_invocation_with_options(
        spawn_request("sonnet"),
        &LaunchOptions {
            lean_environment: true,
            worker_output_directive: Some(TRICKY_DIRECTIVE),
            ..LaunchOptions::default()
        },
    );
    assert!(treated.command.contains(" --autocompact 200k"), "{}", treated.command);
    assert!(treated.command.contains(" --strict-mcp-config"), "{}", treated.command);
    assert!(
        treated.command.contains(" --append-system-prompt "),
        "{}",
        treated.command
    );
}
