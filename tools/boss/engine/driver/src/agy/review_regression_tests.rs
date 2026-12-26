use super::*;

#[test]
fn python_scratch_traversal_and_clustered_programs_are_inspected() {
    let fx = Fixture::new("python-path-options");
    fx.install(WorkerKind::Standard);
    let home = fx.process_home.display();
    let scratch = format!("{home}/.gemini/antigravity-cli/brain/c1/scratch");
    fs::create_dir_all(&scratch).unwrap();
    let run_command_payload = |command: &str| {
        let mut payload = super::run_command_payload(command);
        payload["conversationId"] = json!("c1");
        payload
    };
    let mut cases = Vec::new();
    for path in [
        format!("{scratch}/../../../settings.json"),
        format!("{scratch}/../../c2/scratch/x.py"),
        format!("{scratch}/../.system_generated/logs/transcript_full.jsonl"),
        format!("{home}/.gemini/antigravity-cli/brain/c1/.system_generated/steps/../../logs/transcript_full.jsonl"),
        format!("{scratch}/../../../../config/hooks.json"),
        format!("{home}/.gemini/antigravity-cli/settings.json"),
        format!("{home}/.gemini/config/hooks.json"),
        format!("{home}/.gemini/antigravity-cli/brain/c2/scratch/x.py"),
    ] {
        for prefix in [
            "python3 -c",
            "python3 -Ic",
            "python3 -Bc",
            "python3 -uc",
            "python3 -sc",
            "python3 -Sc",
            "uv run python3 -c",
            "uv run --python python3.12 python3 -c",
            "poetry run python3 -c",
            "pipx run python3 -c",
            "pipx run --python python3.11 python -c",
            "python3.13t -c",
            "python3 -W ignore -X dev -Ic",
        ] {
            cases.push((format!("{prefix} 'print(open(\"{path}\").read())'"), "deny"));
        }
        cases.push((format!("python3 - <<'PY'\nprint(open(\"{path}\").read())\nPY"), "deny"));
        cases.push((format!("python3 -Ic'print(open(\"{path}\").read())'"), "deny"));
    }
    for command in [
        "python3 -Ic 'print(1)'",
        "python3 -Bc 'print(1)'",
        "python3 -uc 'print(1)'",
        "uv run python3 -c 'print(1)'",
    ] {
        cases.push((command.to_owned(), "auto_approve"));
    }
    cases.push((
        format!("python3 -Ic 'print(open(\"{scratch}/lib.rs\").read())'"),
        "auto_approve",
    ));
    let payloads: Vec<_> = cases.iter().map(|(command, _)| run_command_payload(command)).collect();
    let results = authorize_batch(&fx.process_home, &payloads, &[]);
    for ((command, expected), (_, body, stderr)) in cases.iter().zip(results) {
        assert_eq!(decision(&body), *expected, "{command}: {body} {stderr}");
    }
}

#[test]
fn shared_forwarder_updates_do_not_change_live_hooks() {
    let fx = Fixture::new("forwarder-update");
    let log = fx.tmp.path().join("forwarded.json");
    write_exec(&fx.forwarder(), &format!("#!/bin/sh\ncat > '{}'\n", log.display()));
    fx.install(WorkerKind::Standard);
    fs::write(fx.forwarder(), "broken replacement").unwrap();
    verify_attestation(&fx.process_home).unwrap();
    let payload = run_command_payload("echo ok");
    let (_, body, stderr) = authorize(&fx.process_home, &payload);
    assert_eq!(decision(&body), "auto_approve", "{body} {stderr}");
    assert_eq!(fs::read_to_string(log).unwrap(), payload.to_string());
    let hooks: Value = serde_json::from_slice(&fs::read(hooks_file_path(&fx.process_home)).unwrap()).unwrap();
    assert_eq!(
        hooks["boss"],
        json!(authorization_hooks_map(&fx.obs(), fx.interception(|_| {}).feature_flags_path.as_deref()).unwrap())
    );
    let private = gemini_config_dir(&fx.process_home).join("boss-event");
    for event in AGY_HOOK_EVENTS {
        assert!(hooks["boss"][event].to_string().contains(private.to_str().unwrap()));
    }
}

#[test]
fn redirected_push_runs_checkleft_once_on_the_complete_command() {
    let fx = Fixture::new("checkleft-once");
    let log = fx.tmp.path().join("checkleft.log");
    // The real push guard, with a counting stub standing in for checkleft.
    let guard = fx.tmp.path().join("boss-checkleft-push-guard.py");
    write_exec(&guard, crate::CHECKLEFT_PUSH_GUARD_SCRIPT);
    let stub = fx.tmp.path().join("checkleft-stub");
    write_exec(&stub, &format!("#!/bin/sh\necho run >> '{}'\nexit 0\n", log.display()));
    fx.install_with(WorkerKind::Standard, |c| c.checkleft_guard_script = Some(guard));
    // Isolate scheduling from the independent guard that forbids bare pushes.
    super::failure_tests::change_policy(&fx, |p| {
        p["guards"].as_array_mut().unwrap().retain(|g| g["run_once"] == true);
    });
    let runs = |command: &str| -> usize {
        let _ = fs::remove_file(&log);
        let (_, body, stderr) = authorize_with_env(
            &fx.process_home,
            &run_command_payload(command),
            &[("BOSS_CHECKLEFT_BIN", stub.to_str().unwrap())],
        );
        assert_eq!(decision(&body), "auto_approve", "{command}: {body} {stderr}");
        fs::read_to_string(&log).map(|l| l.lines().count()).unwrap_or(0)
    };
    for command in [
        "jj git push 2>&1",
        "jj git push --bookmark x && echo ok 2>&1",
        "echo ok 2>/dev/null; jj git push 2>&1 | tail",
        "echo ok 2>/dev/null && sh -c 'git -C /tmp/repo push 2>&1'",
        "sh -c 'jj git push 2>&1'",
    ] {
        assert_eq!(runs(command), 1, "{command}");
    }
    assert_eq!(runs("echo ok 2>&1"), 0);
}

#[test]
fn reviewer_can_only_write_the_exported_result_artifact() {
    let fx = Fixture::new("reviewer-result");
    fx.install_with(WorkerKind::Reviewer, |c| {
        c.is_standard_worker = false;
        c.is_reviewer = true;
    });
    let result = fx.tmp.path().join("result.json");
    let alias = fx.tmp.path().join("alias.json");
    std::os::unix::fs::symlink(&result, &alias).unwrap();
    expect_payloads(
        &fx.process_home,
        &[
            (
                json!({"toolCall": {"name": "write_file", "args": {"Path": result.clone(), "Contents": "{}"}}}),
                "auto_approve",
                "write result",
            ),
            (
                json!({"toolCall": {"name": "write_file", "args": {"Path": alias, "Contents": "{}"}}}),
                "auto_approve",
                "write alias",
            ),
            (
                json!({"toolCall": {"name": "edit_file", "args": {"Path": result.clone(), "Contents": "{}"}}}),
                "deny",
                "edit result",
            ),
            (
                json!({"toolCall": {"name": "write_file", "args": {"Path": fx.workspace().join("source.rs"), "Contents": "{}"}}}),
                "deny",
                "write source",
            ),
            (
                json!({"toolCall": {"name": "write_file", "args": {"Path": fx.tmp.path().join("other.json"), "Contents": "{}"}}}),
                "deny",
                "write other",
            ),
        ],
        &[("BOSS_STRUCTURED_OUTPUT", result.to_str().unwrap())],
    );
    let payload = json!({"toolCall": {"name": "write_file", "args": {"Path": result, "Contents": "{}"}}});
    assert_eq!(decision(&authorize(&fx.process_home, &payload).1), "deny");
}

#[test]
fn command_name_queries_are_not_executions() {
    let fx = Fixture::new("command-query");
    fx.install(WorkerKind::Standard);
    expect_commands(
        &fx.process_home,
        &[
            ("command -v cube", "auto_approve"),
            ("command -V boss", "auto_approve"),
            ("command -v bossctl", "auto_approve"),
            ("command bossctl", "deny"),
        ],
    );
}

/// Replays the installed hook command itself, so the flags path must travel
/// with the command rather than come from the test's environment.
#[test]
fn installed_hook_command_honours_the_disabled_shell_flag() {
    let fx = Fixture::new("shell-kill-switch");
    fx.install(WorkerKind::Standard);
    let flags = fx.interception(|_| {}).feature_flags_path.unwrap();
    fs::create_dir_all(flags.parent().unwrap()).unwrap();
    let hooks: Value = serde_json::from_slice(&fs::read(hooks_file_path(&fx.process_home)).unwrap()).unwrap();
    let command = hooks["boss"]["PreToolUse"][0]["hooks"][0]["command"].as_str().unwrap();
    let replay = |shell_command: &str| -> Value {
        let adapter = adapter_command(&fx.process_home, &[]);
        let mut child = std::process::Command::new("sh")
            .args(["-c", command])
            .env_remove("BOSS_STRUCTURED_OUTPUT")
            .env_remove("BOSS_FEATURE_FLAGS_PATH")
            .envs(adapter.get_envs().filter_map(|(key, value)| Some((key, value?))))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn installed hook command");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(run_command_payload(shell_command).to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|error| panic!("{error}: {}", String::from_utf8_lossy(&output.stderr)))
    };
    for (enabled, expected) in [(true, "auto_approve"), (false, "deny"), (true, "auto_approve")] {
        fs::write(&flags, format!("shell_noexec_and_literal_for = {enabled}\n")).unwrap();
        for shell_command in ["bash -n tools/check.sh", "for x in a b; do echo $x; done"] {
            let body = replay(shell_command);
            assert_eq!(decision(&body), expected, "flag {enabled}, {shell_command}: {body}");
        }
    }
}
