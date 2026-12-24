//! Replays inspect command strings without executing the worker commands.
use super::*;
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Output, Stdio};

fn invoke(argv: &[String], payload: &Value, cwd: &Path) -> Output {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn reported_commands_through_real_guards_singly_and_in_parallel() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("opencode");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let path_guard = tmp.path().join("path-guard.py");
    std::fs::write(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let git_guard = tmp.path().join("git-store-guard.py");
    std::fs::write(&git_guard, crate::git_store_guard::GIT_STORE_GUARD_SCRIPT).unwrap();
    let push_guard = tmp.path().join("checkleft-guard.py");
    std::fs::write(&push_guard, crate::CHECKLEFT_PUSH_GUARD_SCRIPT).unwrap();
    let flags = tmp.path().join("flags.toml");
    std::fs::write(&flags, "").unwrap();
    let input = PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(workspace.clone())
        .events_socket_path(tmp.path().join("engine/events.sock"))
        .boss_event_path(tmp.path().join("boss-event"))
        .run_id("guard-replay")
        .lease_id("lease")
        .execution_kind("revision_implementation")
        .is_remote(false)
        .path_guard_script(path_guard)
        .git_store_guard_script(git_guard)
        .checkleft_guard_script(push_guard)
        .feature_flags_path(flags.clone())
        .build();
    config::permissions_in(&home, &input).unwrap();
    let guards: Vec<Value> = serde_json::from_slice(&std::fs::read(home.join("guards.json")).unwrap()).unwrap();
    let argv: Vec<String> = guards[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();
    // The report abbreviated echo labels and trailing commands; preserve every
    // supplied command form and use inert labels for the missing echo text.
    let cases = [
        "node --version; pnpm --version; ls web/node_modules >/dev/null 2>&1 && echo present || echo absent; ls web/apps/docs/node_modules",
        "pnpm --version",
        "test -d web/node_modules && echo present || echo absent",
        "test -d web/apps/docs/node_modules && echo present || echo absent",
        "sed -n '680,760p' nativelink-util/src/metrics.rs && sed -n '890,980p' nativelink-util/src/metrics.rs",
        "jj git root; git --git-dir=\"$(jj git root)\" rev-parse --short HEAD",
        "jj git export --help | head; jj git clone --help | head",
    ];
    let shared = crate::hook_guards::guard_commands(&ToolUseInterceptionConfig::from_permission_input(&input));
    let check = |command: &str| {
        let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": workspace});
        let output = invoke(&argv, &payload, &workspace);
        let response = String::from_utf8_lossy(&output.stdout);
        eprintln!(
            "Bedrock {command:?}: {} {response} {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        for guard in &shared {
            let result = invoke(
                &["/bin/sh".into(), "-c".into(), guard.command.clone()],
                &payload,
                &workspace,
            );
            let stdout = String::from_utf8_lossy(&result.stdout);
            let stderr = String::from_utf8_lossy(&result.stderr);
            assert!(
                result.status.success(),
                "shared guard {} rejected {command:?}: status={} stdout={stdout} stderr={stderr}",
                guard.name,
                result.status
            );
            if !stdout.trim().is_empty() {
                let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|err| {
                    panic!(
                        "shared guard {} emitted invalid JSON for {command:?}: {err}\nstdout={stdout}",
                        guard.name
                    )
                });
                let decision = parsed.get("decision").and_then(Value::as_str);
                let permission = parsed
                    .get("hookSpecificOutput")
                    .and_then(|v| v.get("permissionDecision"))
                    .and_then(Value::as_str);
                assert!(
                    !matches!(decision, Some("block" | "deny")) && permission != Some("deny"),
                    "shared guard {} denied {command:?}: {stdout}",
                    guard.name
                );
            }
        }
        let codex = invoke(
            &[
                "python3".into(),
                "-c".into(),
                crate::codex::codex_tool_surface_guard_script(),
            ],
            &payload,
            &workspace,
        );
        let codex_stdout = String::from_utf8_lossy(&codex.stdout);
        let codex_stderr = String::from_utf8_lossy(&codex.stderr);
        assert!(
            codex.status.success(),
            "codex tool-surface guard failed on {command:?}: status={} stdout={codex_stdout} stderr={codex_stderr}",
            codex.status
        );
        let codex_parsed: Value = serde_json::from_str(codex_stdout.trim()).unwrap_or_else(|err| {
            panic!("codex tool-surface guard emitted invalid JSON for {command:?}: {err}\nstdout={codex_stdout}")
        });
        assert_eq!(
            codex_parsed["decision"], "approve",
            "codex tool-surface guard denied {command:?}: {codex_stdout}"
        );
        if command.contains("$(") {
            assert!(!output.status.success());
            assert!(response.contains("command substitution is structurally denied"));
        } else {
            assert!(output.status.success(), "{command}: {response}");
        }
    };
    for command in cases {
        check(command);
    }
    std::thread::scope(|scope| {
        for command in cases {
            scope.spawn(move || check(command));
        }
    });
    // The existing guard chain remains installed when the classifier is off.
    std::fs::write(&flags, "interpreter_exit_action_classification = false\n").unwrap();
    let payload = json!({"tool_name": "Bash", "tool_input": {"command": "node --version"}, "cwd": workspace});
    let disabled = invoke(&argv, &payload, &workspace);
    assert!(!disabled.status.success());
    assert!(String::from_utf8_lossy(&disabled.stdout).contains("REPL"));
    std::fs::write(&flags, "interpreter_exit_action_classification = true\n").unwrap();
    assert!(invoke(&argv, &payload, &workspace).status.success());
}

#[test]
fn inner_denial_diagnostic_starts_on_its_own_line() {
    let script = format!(
        r#"
import contextlib, io, json, re, shlex, subprocess, sys
from types import SimpleNamespace
EXPORTED_PATH_VARS = ()
{helpers}
def fail_closed(reason):
    raise RuntimeError(reason)
def run_bounded(*args, **kwargs):
    return SimpleNamespace(stderr="unterminated reason", stdout="", returncode=2)
output = io.StringIO()
with contextlib.redirect_stderr(output):
    try:
        run_guards_shared(
            {{"diagnostics": True, "guards": [{{"name": "inner", "command": "unused"}}]}},
            {{"tool_name": "Read", "tool_use_id": "call"}}, fail_closed, fail_closed)
    except RuntimeError:
        pass
    else:
        raise AssertionError("guard must deny")
lines = output.getvalue().splitlines()
assert lines[0] == "unterminated reason", lines
record = json.loads(lines[1].removeprefix("Boss PreToolUse denial "))
assert record["guard"] == "inner", record
assert record["outcome"] == "exit_code", record
assert record["duration_ms"] >= 0, record
"#,
        helpers = crate::guard_python::ADAPTER_SHELL_HELPERS_PY,
    );
    let output = Command::new("python3").args(["-c", &script]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

#[test]
fn syntax_checks_and_literal_for_loops_through_full_opencode_guards() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("opencode");
    let data_dir = tmp.path().join("engine-data");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    let path_guard = tmp.path().join("path-guard.py");
    std::fs::write(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let git_guard = tmp.path().join("git-store-guard.py");
    std::fs::write(&git_guard, crate::git_store_guard::GIT_STORE_GUARD_SCRIPT).unwrap();
    let push_guard = tmp.path().join("checkleft-guard.py");
    std::fs::write(&push_guard, crate::CHECKLEFT_PUSH_GUARD_SCRIPT).unwrap();
    let flags = tmp.path().join("flags.toml");
    std::fs::write(&flags, "").unwrap();
    let input = PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(workspace.clone())
        .events_socket_path(data_dir.join("events.sock"))
        .boss_event_path(tmp.path().join("boss-event"))
        .run_id("guard-replay-noexec-for")
        .lease_id("lease")
        .execution_kind("revision_implementation")
        .is_remote(false)
        .path_guard_script(path_guard)
        .git_store_guard_script(git_guard)
        .checkleft_guard_script(push_guard)
        .feature_flags_path(flags.clone())
        .build();
    config::permissions_in(&home, &input).unwrap();
    let guards: Vec<Value> = serde_json::from_slice(&std::fs::read(home.join("guards.json")).unwrap()).unwrap();
    let argv: Vec<String> = guards[0]["argv"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_owned())
        .collect();

    let run = |command: &str| {
        let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}, "cwd": workspace});
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .current_dir(&workspace)
            .env("BOSS_REFUSE_BARE_RUST", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        (
            output.status.success(),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    };

    for allowed in [
        "bash -n tools/remote-execution/nativelink/hub-health.sh && bash -n tools/remote-execution/tests/hub_health_test.sh && echo OK",
        "bash -n .buildkite/steps/tests/remote_execution_test.sh && bash -n tools/remote-execution/tests/config_test.sh",
        "sh -n tools/check.sh",
        "zsh -n tools/check.sh",
        "bash -n -- -c",
        r#"for t in BossTestsShard3 BossTestsShard4; do echo "== $t"; bazel query "labels(srcs, //tools/boss/app-macos:$t)" 2>/dev/null | rg 'CoordinatorThreads'; done"#,
        r#"for v in none false exact all true; do echo "=== $v"; jj --ignore-working-copy diff --config "diff.renames=\"$v\"" --types; done"#,
    ] {
        let (ok, stdout, stderr) = run(allowed);
        assert!(
            ok,
            "expected allow for {allowed:?}, got stdout={stdout} stderr={stderr}"
        );
    }

    let data_dir_redirect = format!(
        "for x in safe.txt {}/secret; do echo hi > \"$x\"; done",
        data_dir.display()
    );
    for (denied, expected_reason) in [
        ("for cmd in echo sudo; do $cmd id; done", "sudo"),
        ("for tool in bazel cargo; do $tool test //foo; done", "cargo"),
        ("for sub in status push; do git $sub; done", "push"),
        (data_dir_redirect.as_str(), "Boss"),
        ("bash -n -c 'echo hi'", "-c"),
        ("bash -n -c", "-c"),
        ("bash -n <(echo id)", "stdin redirection"),
        ("bash -n +n tools/check.sh", "extra option"),
        ("set +n; bash tools/check.sh", "bash -n"),
        (
            "for a in x y; do for b in 1 2; do echo $a$b; done; done",
            "nested for loops",
        ),
        ("for x in $(echo a b); do echo $x; done", "command substitution"),
        ("for x in $ITEMS; do echo $x; done", "literal words"),
        ("for x in *.sh; do echo $x; done", "literal words"),
        ("for v in \"\"; do $v bash -c 'sudo id'; done", "empty value"),
        ("IFS=,; for c in 'git,push'; do $c; done", "IFS is modified"),
        ("for IFS in ,; do echo ok; done", "cannot shadow IFS"),
    ] {
        let (ok, stdout, stderr) = run(denied);
        assert!(
            !ok,
            "expected deny for {denied:?}, got allow stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains(expected_reason) || stderr.contains(expected_reason),
            "for {denied:?}: expected {expected_reason:?} in stdout={stdout} stderr={stderr}"
        );
    }

    // Disabling the kill switch restores the prior refusal behavior on the next call.
    std::fs::write(&flags, "shell_noexec_and_literal_for = false\n").unwrap();
    for (denied, expected_reason) in [
        (
            "bash -n tools/check.sh",
            "shell stdin or script execution cannot be inspected",
        ),
        ("for x in a b; do echo $x; done", "unsupported shell control"),
    ] {
        let (ok, stdout, stderr) = run(denied);
        assert!(
            !ok,
            "expected deny with flag off for {denied:?}, got allow stdout={stdout} stderr={stderr}"
        );
        assert!(
            stdout.contains(expected_reason) || stderr.contains(expected_reason),
            "with flag off for {denied:?}: expected {expected_reason:?} in stdout={stdout} stderr={stderr}"
        );
    }
    std::fs::write(&flags, "shell_noexec_and_literal_for = true\n").unwrap();
    for allowed in ["bash -n tools/check.sh", "for x in a b; do echo $x; done"] {
        let (ok, stdout, stderr) = run(allowed);
        assert!(
            ok,
            "expected allow with flag on for {allowed:?}, got stdout={stdout} stderr={stderr}"
        );
    }
}
