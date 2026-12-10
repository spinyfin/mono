//! End-to-end tests for the `ci_watch_guard` Bash gate: the script is run with
//! a JSON payload on stdin, and the settings wiring is checked for who gets it.

use super::super::*;
use super::helpers::*;
use crate::driver::LaunchOptions;
use boss_engine_driver::experiment_guards::{CI_WATCH_GUARD_SCRIPT_NAME, ci_watch_guard_script};

fn run_ci_guard_raw(stdin: &str) -> (String, String) {
    run_guard_script(CI_WATCH_GUARD_SCRIPT_NAME, ci_watch_guard_script(), stdin)
}

fn run_ci_guard(command: &str) -> (String, String) {
    run_ci_guard_raw(&serde_json::json!({"tool_name": "Bash", "tool_input": {"command": command}}).to_string())
}

#[test]
fn watching_ci_is_refused_with_a_pointer_to_the_engine_rule() {
    for command in [
        "gh pr checks --watch",
        "gh pr checks 123 --watch",
        "gh pr checks --watch --fail-fast",
        "gh pr checks --watch=true",
        "gh -R spinyfin/mono pr checks --watch",
        "gh --repo spinyfin/mono pr checks 5 --watch",
        "gh run watch",
        "gh run watch 12345 --exit-status",
        "gh run watch $(gh run list --limit 1 --json databaseId -q '.[0].databaseId')",
    ] {
        let (decision, reason) = run_ci_guard(command);
        assert_eq!(decision, "block", "{command}");
        assert!(reason.contains("engine already watches CI"), "{command}: {reason}");
    }
}

#[test]
fn a_watch_hidden_in_a_compound_or_wrapped_command_is_still_refused() {
    for command in [
        "cd /tmp && gh pr checks --watch",
        "jj git fetch; gh run watch",
        "gh pr checks --watch | tee out.txt",
        "env GH_TOKEN=x gh pr checks --watch",
        "env -u GH_TOKEN gh pr checks --watch",
        "timeout 600 gh pr checks --watch",
        "timeout -s KILL 600 gh run watch",
        "timeout -s SIGTERM 10 gh pr checks --watch",
        "bash -c 'gh pr checks --watch'",
        "sh -lc \"gh run watch 9\"",
        "dash -c 'gh run watch'",
        "bash -ce 'gh run watch'",
        "bash -cl 'gh pr checks --watch'",
        "ksh -c 'gh pr checks --watch'",
        "bash -c'gh pr checks --watch'",
        "bash --command 'gh run watch'",
        "flock -c 'gh run watch' lk",
        "flock lk -c 'gh pr checks --watch'",
        "script -q --command='gh pr checks --watch' out",
        "su -c 'gh run watch'",
        "find . -exec gh run watch \\;",
        "FOO=1 gh run watch",
        "echo ready\ngh pr checks --watch",
        "jj git push\ngh run watch",
        "bash -c 'echo ready\ngh pr checks --watch'",
    ] {
        let (decision, _) = run_ci_guard(command);
        assert_eq!(decision, "block", "{command}");
    }
}

#[test]
fn one_shot_ci_reads_and_other_commands_are_approved() {
    for command in [
        "gh pr checks",
        "gh pr checks 123",
        "gh pr checks --json name,state",
        "gh run list --limit 5",
        "gh run view 123 --log-failed",
        "gh pr view 5 --json statusCheckRollup",
        "gh pr create --title watch",
        "echo gh pr checks --watch",
        "rg -n 'gh run watch' docs/",
        "git commit -m 'gh pr checks --watch'",
        "git commit -m 'title\ngh pr checks --watch'",
        "echo 'gh run watch'",
        "bazel test //...",
        "gh pr diff --watch-me",
    ] {
        let (decision, reason) = run_ci_guard(command);
        assert_eq!(decision, "approve", "{command}: {reason}");
    }
}

#[test]
fn an_unparseable_or_unexpected_payload_fails_open() {
    for stdin in [
        "not json at all",
        "",
        "[]",
        "null",
        r#"{"tool_name":"Bash"}"#,
        r#"{"tool_name":"Bash","tool_input":"gh run watch"}"#,
        r#"{"tool_name":"Bash","tool_input":{"command":7}}"#,
        r#"{"tool_name":"Bash","tool_input":{"command":"   "}}"#,
        r#"{"tool_name":"Read","tool_input":{"command":"gh run watch"}}"#,
    ] {
        let (decision, _) = run_ci_guard_raw(stdin);
        assert_eq!(decision, "approve", "payload {stdin:?}");
    }
}

fn ci_watch_command(parsed: &serde_json::Value) -> Option<(String, String)> {
    parsed["hooks"]["PreToolUse"].as_array()?.iter().find_map(|e| {
        let command = e["hooks"][0]["command"].as_str()?;
        command
            .contains(CI_WATCH_GUARD_SCRIPT_NAME)
            .then(|| (e["matcher"].as_str().unwrap_or_default().to_owned(), command.to_owned()))
    })
}

fn treated() -> LaunchOptions {
    LaunchOptions {
        ci_watch_guard: true,
        ..LaunchOptions::default()
    }
}

#[test]
fn a_treated_standard_worker_gets_the_ci_watch_gate_on_the_bash_tool() {
    let input = sample_input();
    let parsed: serde_json::Value =
        serde_json::from_str(&render_settings_json_with_options(&input, &ClaudeDriver, &treated())).unwrap();
    let (matcher, command) = ci_watch_command(&parsed).expect("treated worker carries the CI-watch gate");
    assert_eq!(matcher, "Bash");
    assert!(command.contains("[ -f "), "{command}");
    assert!(command.contains("] || exit 0; python3 "), "{command}");
    assert!(
        command.contains(&shell_quote(&ci_watch_guard_script_path().display().to_string())),
        "{command}"
    );
    assert!(
        !parsed["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap()
            .contains(CI_WATCH_GUARD_SCRIPT_NAME),
        "the boss-event forwarder stays first",
    );
}

#[test]
fn control_default_reviewer_and_remote_workers_carry_no_ci_watch_gate() {
    let input = sample_input();
    let render = |input: &WorkerSetupInput, options: &LaunchOptions| -> serde_json::Value {
        serde_json::from_str(&render_settings_json_with_options(input, &ClaudeDriver, options)).unwrap()
    };
    assert!(ci_watch_command(&render(&input, &LaunchOptions::default())).is_none());
    assert!(
        ci_watch_command(&render(
            &input,
            &LaunchOptions {
                ranged_reads: true,
                ..LaunchOptions::default()
            }
        ))
        .is_none()
    );
    for kind in [
        WorkerKind::Reviewer,
        WorkerKind::Triage,
        WorkerKind::AnswerAgent,
        WorkerKind::ReviewGuide,
        WorkerKind::Progression,
    ] {
        let mut other = sample_input();
        other.worker_kind = kind.clone();
        assert!(
            ci_watch_command(&render(&other, &treated())).is_none(),
            "{kind:?} is never treated",
        );
    }
    let remote: serde_json::Value = serde_json::from_str(&render_remote_settings_json(&input, &ClaudeDriver)).unwrap();
    assert!(
        ci_watch_command(&remote).is_none(),
        "the script is never shipped to a remote host"
    );
}

#[test]
fn writing_the_workspace_materialises_the_ci_watch_gate_only_when_treated() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    let script = ci_watch_guard_script_path();
    let _ = std::fs::remove_dir_all(script.parent().unwrap());

    write_workspace_files(&input, &ClaudeDriver).unwrap();
    assert!(!script.exists(), "an untreated launch writes no CI-watch gate");

    write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
    assert_eq!(std::fs::read_to_string(&script).unwrap(), ci_watch_guard_script());
}

#[test]
fn a_missing_ci_watch_script_fails_open_instead_of_exit_2() {
    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    write_workspace_files_with_options(&input, &ClaudeDriver, &treated()).unwrap();
    let parsed: serde_json::Value =
        serde_json::from_str(&render_settings_json_with_options(&input, &ClaudeDriver, &treated())).unwrap();
    let command = ci_watch_command(&parsed)
        .expect("treated worker carries the CI-watch gate")
        .1;
    let script = ci_watch_guard_script_path();
    assert!(script.exists(), "the rendered command names a materialised script");
    std::fs::remove_file(&script).unwrap();

    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_ne!(
        out.status.code(),
        Some(2),
        "a reaped cost-guard script must not be Claude Code's blocking exit; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        out.status.success(),
        "missing cost-guard script must fail open: {:?}\nstderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn assert_ci_settings(ci_build: bool) {
    use crate::feature_flags::{CI_WATCH_GUARD_EXPERIMENT, ExperimentArm, ExperimentArmSet, RANGED_READS_EXPERIMENT};
    use crate::work::{TreatmentApplication, TreatmentApplications};
    use std::io::Write as _;

    let _shared = lock_shared_settings_dir();
    let _home = ClaudeConfigGuard::new();
    let dir = TempDir::new().unwrap();
    let input = WorkerSetupInput {
        workspace_path: dir.path().to_path_buf(),
        ..sample_input()
    };
    let mut arms = ExperimentArmSet::new();
    arms.insert(RANGED_READS_EXPERIMENT, ExperimentArm::Treatment);
    arms.insert(CI_WATCH_GUARD_EXPERIMENT, ExperimentArm::Treatment);
    let mut control_hooks = None;
    // Exercise the same recorded prompt decisions and option resolver used by spawn.
    for applied in [false, true] {
        let mut applications = TreatmentApplications::new();
        if !ci_build {
            let key = crate::feature_flags::flags::ci_as_checkleft::KEY;
            arms.insert(
                key,
                if applied {
                    ExperimentArm::Treatment
                } else {
                    ExperimentArm::Control
                },
            );
            applications.insert(
                key.to_owned(),
                if applied {
                    TreatmentApplication::applied(Some("prompt_and_launch_option"))
                } else {
                    TreatmentApplication::not_applied("control")
                },
            );
        }
        let options = crate::runner::pane_spawn::resolve_tool_guard_experiments(
            LaunchOptions::default(),
            "claude",
            &arms,
            true,
            ci_build && applied,
            &applications,
        );
        write_workspace_files_with_options(&input, &ClaudeDriver, &options).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&render_settings_json_with_options(&input, &ClaudeDriver, &options)).unwrap();
        let mut hooks = parsed["hooks"]["PreToolUse"].as_array().unwrap().clone();
        assert!(
            hooks
                .iter()
                .any(|hook| hook.to_string().contains("boss-read-range-guard.py"))
        );
        if applied {
            assert!(ci_watch_command(&parsed).is_none());
            assert_eq!(Some(hooks), control_hooks, "all other hooks remain installed");
        } else {
            let (_, command) = ci_watch_command(&parsed).expect("control installs the CI-watch hook");
            let mut child = std::process::Command::new("sh")
                .args(["-c", &command])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(br#"{"tool_name":"Bash","tool_input":{"command":"gh pr checks --watch"}}"#)
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let decision: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(decision["decision"], "block");
            hooks.retain(|hook| !hook.to_string().contains(CI_WATCH_GUARD_SCRIPT_NAME));
            control_hooks = Some(hooks);
        }
    }
}

#[test]
fn ci_build_settings_exempt_only_the_ci_watch_hook() {
    assert_ci_settings(true);
}

#[test]
fn ci_as_checkleft_settings_exempt_only_the_ci_watch_hook() {
    assert_ci_settings(false);
}
