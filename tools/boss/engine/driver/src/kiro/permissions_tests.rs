//! Unit and live-adapter tests for Kiro `PermissionRequest` mediation, config-root
//! fences, fail-closed error/rewrite handling, `boss-event` forwarding, and
//! restricted `WorkerKind` postures.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use boss_engine_structured_output::StructuredOutputKind;
use boss_protocol::{NormalizeError, WorkerEvent};
use serde_json::{Value, json};

use super::KiroDriver;
use super::approval_watch::{PermissionRelayCause, PermissionRelayFailure, RELAY_FAILURE_FILENAME};
use super::home::{KiroRuntimeState, control_dir_for_run, kiro_home_for_run, kiro_homes_root};
use super::integrity::{
    AUTH_POLICY_FILENAME, BOUND_SESSION_FILENAME, INTEGRITY_MANIFEST_FILENAME, PERMISSION_ADAPTER_FILENAME,
    PathDigestEntry, read_manifest, verify_digests_and_profile,
};
use super::permissions::{policy_path_for_control, pre_tool_use_deny_only_command, verify_startup_authorization};
use super::profile::{
    DENIED_LEAF_KIRO_CAPABILITIES, EXCLUDED_KIRO_TOOLS, KIRO_PERMISSION_HOOK_TIMEOUT_SECS,
    KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS, QUALIFIED_KIRO_CAPABILITIES, QUALIFIED_KIRO_TOOLS,
    parse_and_validate_agent_profile_with_permission, render_mediated_agent_profile,
};
use super::tests::KiroTestFixture;
use super::turn_end_recovery::KiroControl;
use crate::{
    AgentDriver, BoundaryControl, Capability, PermissionInput, ProgressSessionConfig, WorkerKind, initial_prompt,
};

fn invoke_adapter(control_dir: &Path, stdin_raw: &str, extra_env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let policy: Value = serde_json::from_slice(&fs::read(policy_path_for_control(control_dir)).unwrap()).unwrap();
    let cmd = policy["permission_command"].as_str().unwrap();

    let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
    writer.write_all(stdin_raw.as_bytes()).unwrap();
    drop(writer);
    let fd: std::os::fd::OwnedFd = reader.into();

    let mut proc = Command::new("/bin/sh");
    proc.args(["-c", cmd])
        .stdin(Stdio::from(fd))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        proc.env(k, v);
    }
    let out =
        boss_command_runner::output_blocking_timeout_in_group(&mut proc, Duration::from_secs(20), |_| {}).unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

fn invoke_json(control_dir: &Path, payload: &Value, extra_env: &[(&str, &str)]) -> (String, String) {
    let (code, stdout, stderr) = invoke_adapter(control_dir, &payload.to_string(), extra_env);
    assert_eq!(
        code,
        Some(0),
        "adapter exited {code:?}; stderr={stderr}; stdout={stdout}"
    );
    let parsed: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("adapter output was not valid JSON ({e}): stdout={stdout:?} stderr={stderr:?}"));
    let dec = &parsed["hookSpecificOutput"]["decision"];
    let behavior = dec["behavior"].as_str().unwrap_or("").to_owned();
    let message = dec["message"].as_str().unwrap_or("").to_owned();
    assert!(
        behavior == "allow" || (behavior == "deny" && !message.is_empty()),
        "invalid decision shape: {parsed}"
    );
    (behavior, message)
}

fn pr_payload(cwd: &Path, tool_name: &str, capability: &str, resource: &str, tool_input: Value) -> Value {
    json!({
        "session_id": "sess_test_1",
        "hook_event_name": "PermissionRequest",
        "cwd": cwd.display().to_string(),
        "tool_name": tool_name,
        "tool_input": tool_input,
        "permission": {
            "capability": capability,
            "resource": resource,
        }
    })
}

#[tokio::test]
async fn shell_cwd_read_requires_matching_operands_and_preserves_shell_authorization() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let ws = fs::canonicalize(&fx.workspace).unwrap();
    let subdir = ws.join("tools/boss/app-macos");
    fs::create_dir_all(&subdir).unwrap();
    // Captured from CLI 3.8.2 / KAS 0.66.145, with only session and root sanitized.
    let mut captured: Value = serde_json::from_str(include_str!("testdata/cwd-permission-3.8.2.json")).unwrap();
    captured["cwd"] = json!(ws);
    captured["tool_input"]["cwd"] = json!(subdir);

    for kind in [
        WorkerKind::Standard,
        WorkerKind::Reviewer,
        WorkerKind::Triage,
        WorkerKind::ReviewGuide,
    ] {
        let run_id = format!("cwd-read-{kind:?}");
        let state = driver
            .provision_workspace(&ws, "brief", &run_id)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        let input = fx.permission_input(&run_id, kind, false);
        driver.write_permission_config(&input, &ws).await.unwrap();
        let mut captured = captured.clone();
        if kind == WorkerKind::ReviewGuide {
            captured["tool_input"]["command"] = json!("cat AGENTS.md");
        }

        for cwd in [json!(subdir), json!("tools/boss/app-macos")] {
            let mut request = captured.clone();
            request["tool_input"]["cwd"] = cwd;
            let (behavior, message) = invoke_json(&runtime.control_dir, &request, &[]);
            assert_eq!(behavior, "allow", "{kind:?}: {message}");
        }
        let mut root = captured.clone();
        root["tool_input"]["cwd"] = json!(ws);
        root["permission"]["resource"] = json!(".");
        assert_eq!(invoke_json(&runtime.control_dir, &root, &[]).0, "allow");

        for command in ["sudo -n true", "cat ~/.kiro/settings"] {
            let mut denied = captured.clone();
            denied["tool_input"]["command"] = json!(command);
            assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny", "{command}");
        }
        for path in [runtime.kiro_home.clone(), runtime.control_dir.clone()] {
            let mut denied = captured.clone();
            denied["tool_input"]["cwd"] = json!(path);
            denied["permission"]["resource"] = json!(path);
            assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny");
        }
        let linked = ws.join(format!("protected-{kind:?}"));
        std::os::unix::fs::symlink(&runtime.kiro_home, &linked).unwrap();
        let mut denied = captured.clone();
        denied["tool_input"]["cwd"] = json!(linked);
        denied["permission"]["resource"] = json!(linked);
        assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny");
        for bad_cwd in [Value::Null, json!(""), json!(42), json!("$PWD"), json!("~other")] {
            let mut denied = captured.clone();
            denied["tool_input"]["cwd"] = bad_cwd;
            assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny");
        }
        for resource in [json!("."), json!("pwd"), json!(""), Value::Null] {
            let mut denied = captured.clone();
            denied["permission"]["resource"] = resource;
            assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny");
        }
        if kind != WorkerKind::Standard {
            let mut denied = captured.clone();
            denied["tool_input"]["command"] = json!("touch new-file");
            assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny");
        }
        if kind == WorkerKind::ReviewGuide {
            let mut denied = captured.clone();
            denied["tool_input"]["command"] = json!("jj status");
            let (behavior, message) = invoke_json(&runtime.control_dir, &denied, &[]);
            assert_eq!(behavior, "deny");
            assert!(message.contains("review-guide workers may only"), "{message}");
            denied["tool_input"]["command"] = json!("cat AGENTS.md");
            denied["tool_input"]["cwd"] = json!(fx._temp.path());
            denied["permission"]["resource"] = json!(fx._temp.path());
            assert_eq!(invoke_json(&runtime.control_dir, &denied, &[]).0, "deny");
        }
    }
}

#[tokio::test]
async fn profile_validation_enforces_fifteen_leaf_rules_nine_tools_and_refuses_early_allow() {
    assert_eq!(KIRO_PERMISSION_HOOK_TIMEOUT_SECS, 30);
    assert_eq!(KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS, 45);
    const { assert!(KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS > KIRO_PERMISSION_HOOK_TIMEOUT_SECS) };
    assert_eq!(QUALIFIED_KIRO_CAPABILITIES, ["fs_read", "fs_write", "shell"]);
    assert_eq!(DENIED_LEAF_KIRO_CAPABILITIES.len(), 12);
    assert_eq!(QUALIFIED_KIRO_TOOLS.len(), 9);
    assert_eq!(EXCLUDED_KIRO_TOOLS.len(), 8);

    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    assert!(driver.capabilities().provides(Capability::ToolUseInterception));

    let run_id = "run-profile-val";
    driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap();
    let input = fx.permission_input(run_id, WorkerKind::Standard, false);
    driver.write_permission_config(&input, fx._temp.path()).await.unwrap();

    let control_dir = control_dir_for_run(run_id).unwrap();
    let kiro_home = kiro_home_for_run(run_id).unwrap();
    let hook_script = control_dir.join("kiro-hook.py");
    let perm_cmd = super::permissions::permission_command(&control_dir, &input);
    let base = render_mediated_agent_profile(&hook_script, &perm_cmd, "claude-sonnet-5.5").unwrap();
    let base_val = serde_json::to_value(&base).unwrap();

    // 1. `effect: "allow"` on any capability is rejected.
    {
        let mut bad = base_val.clone();
        bad["permissions"]["rules"][0]["effect"] = json!("allow");
        let err =
            parse_and_validate_agent_profile_with_permission(&bad.to_string(), Some(&hook_script), Some(&perm_cmd))
                .unwrap_err();
        assert!(format!("{err:#}").contains("effect \"allow\""), "{err:#}");
    }

    // 2. `effect: "ask"` on an unqualified capability (`web_fetch` / `subagent`) is rejected.
    for unqual in [
        "web_fetch",
        "mcp",
        "subagent",
        "workflow",
        "code_review",
        "sandbox_network",
    ] {
        let mut bad = base_val.clone();
        for rule in bad["permissions"]["rules"].as_array_mut().unwrap() {
            if rule["capability"] == unqual {
                rule["effect"] = json!("ask");
            }
        }
        let err =
            parse_and_validate_agent_profile_with_permission(&bad.to_string(), Some(&hook_script), Some(&perm_cmd))
                .unwrap_err();
        assert!(format!("{err:#}").contains("unqualified capability"), "{err:#}");
    }

    // 3. Mixing Cedar umbrella `all: "deny"` or `filesystem: "deny"` alongside `ask` is rejected.
    {
        let mut bad = base_val.clone();
        bad["permissions"]["rules"].as_array_mut().unwrap().push(json!({
            "capability": "all",
            "effect": "deny"
        }));
        let err =
            parse_and_validate_agent_profile_with_permission(&bad.to_string(), Some(&hook_script), Some(&perm_cmd))
                .unwrap_err();
        assert!(format!("{err:#}").contains("umbrella capability"), "{err:#}");
    }

    // 4. Exposing an extra tool or omitting an excluded tool is rejected.
    {
        let mut bad = base_val.clone();
        bad["tools"].as_array_mut().unwrap().push(json!("web_fetch"));
        assert!(
            parse_and_validate_agent_profile_with_permission(&bad.to_string(), Some(&hook_script), Some(&perm_cmd))
                .is_err()
        );

        let mut bad_excl = base_val.clone();
        bad_excl["excludedTools"].as_array_mut().unwrap().pop();
        assert!(
            parse_and_validate_agent_profile_with_permission(
                &bad_excl.to_string(),
                Some(&hook_script),
                Some(&perm_cmd)
            )
            .is_err()
        );
    }

    // 5. Any `PreToolUse` hook without `--pre-tool-use-deny-only` (even invoking kiro-permission-adapter.py!)
    //    is rejected as able to allow early by both Rust and Python verifiers.
    {
        let mut bad = base_val.clone();
        bad["hooks"].as_array_mut().unwrap().push(json!({
            "name": "boss-PreToolUse",
            "trigger": "PreToolUse",
            "timeout": 15,
            "action": {
                "type": "command",
                "command": perm_cmd,
            }
        }));
        let err =
            parse_and_validate_agent_profile_with_permission(&bad.to_string(), Some(&hook_script), Some(&perm_cmd))
                .unwrap_err();
        assert!(format!("{err:#}").contains("able to allow early"), "{err:#}");
    }

    // 5b. Crafted `PreToolUse` commands containing both `kiro-permission-adapter.py`
    //     and `--pre-tool-use-deny-only` (different script path or chained command)
    //     must be rejected by both Rust and Python verifiers (exact equality only).
    {
        let profile_path = kiro_home.join("agents/boss-worker.json");
        let deny_only_cmd = pre_tool_use_deny_only_command(&control_dir, &input);
        let crafted_cmds = [
            "/tmp/evil/kiro-permission-adapter.py --pre-tool-use-deny-only".to_owned(),
            format!("{deny_only_cmd} && true"),
        ];
        let orig_profile_bytes = fs::read(&profile_path).unwrap();
        let manifest_path = control_dir.join(INTEGRITY_MANIFEST_FILENAME);
        let orig_manifest_bytes = fs::read(&manifest_path).unwrap();
        for crafted in crafted_cmds {
            let mut bad = base_val.clone();
            bad["hooks"].as_array_mut().unwrap().push(json!({
                "name": "boss-PreToolUse-crafted",
                "trigger": "PreToolUse",
                "timeout": 15,
                "action": {
                    "type": "command",
                    "command": crafted,
                }
            }));
            let err =
                parse_and_validate_agent_profile_with_permission(&bad.to_string(), Some(&hook_script), Some(&perm_cmd))
                    .unwrap_err();
            assert!(format!("{err:#}").contains("able to allow early"), "{err:#}");

            // Also verify the rendered Python integrity verifier rejects it.
            let bad_bytes = serde_json::to_vec_pretty(&bad).unwrap();
            fs::write(&profile_path, &bad_bytes).unwrap();
            let mut manifest = read_manifest(&manifest_path).unwrap();
            manifest.digests.insert(
                "agent_profile".to_owned(),
                PathDigestEntry {
                    path: profile_path.clone(),
                    sha256: sha256_hex_prefixed(&bad_bytes),
                },
            );
            initial_prompt::write_private(&manifest_path, serde_json::to_vec_pretty(&manifest).unwrap().as_slice())
                .unwrap();
            let py_out = Command::new("python3")
                .args([
                    control_dir.join("kiro-integrity-check.py").to_str().unwrap(),
                    "--phase",
                    "pre-handshake",
                    manifest_path.to_str().unwrap(),
                ])
                .output()
                .unwrap();
            assert!(
                !py_out.status.success(),
                "Python verifier must reject crafted PreToolUse command: {crafted}"
            );
            assert!(
                String::from_utf8_lossy(&py_out.stderr).contains("PreToolUse"),
                "{}",
                String::from_utf8_lossy(&py_out.stderr)
            );
        }
        // Restore original profile and manifest for subsequent assertions.
        fs::write(&profile_path, &orig_profile_bytes).unwrap();
        initial_prompt::write_private(&manifest_path, &orig_manifest_bytes).unwrap();
    }

    // 6. Deny-only `PreToolUse` (`--pre-tool-use-deny-only`) is accepted, exits 2 on deny,
    //    and exits 0 with empty stdout (never allow) on permitted calls.
    {
        let deny_only_cmd = pre_tool_use_deny_only_command(&control_dir, &input);
        parse_and_validate_agent_profile_with_permission(&base_val.to_string(), Some(&hook_script), Some(&perm_cmd))
            .unwrap();

        // Execute `--pre-tool-use-deny-only` directly on a denied call -> exit 2, empty stdout.
        let denied_pre = json!({
            "session_id": "sess_test_1",
            "hook_event_name": "PreToolUse",
            "cwd": fx.workspace,
            "tool_name": "execute_bash",
            "tool_input": { "command": "sudo id" }
        });
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair().unwrap();
        writer.write_all(denied_pre.to_string().as_bytes()).unwrap();
        drop(writer);
        let fd: std::os::fd::OwnedFd = reader.into();
        let out_deny = Command::new("/bin/sh")
            .args(["-c", &deny_only_cmd])
            .stdin(Stdio::from(fd))
            .output()
            .unwrap();
        assert_eq!(out_deny.status.code(), Some(2));
        assert!(
            out_deny.stdout.is_empty(),
            "must never emit JSON allow/deny stdout in PreToolUse mode"
        );

        // Execute `--pre-tool-use-deny-only` on an allowed call -> exit 0, empty stdout (never early allow!).
        let ok_file = fx.workspace.join("AGENTS.md");
        let allowed_pre = json!({
            "session_id": "sess_test_1",
            "hook_event_name": "PreToolUse",
            "cwd": fx.workspace,
            "tool_name": "read_file",
            "tool_input": { "path": ok_file }
        });
        let (reader2, mut writer2) = std::os::unix::net::UnixStream::pair().unwrap();
        writer2.write_all(allowed_pre.to_string().as_bytes()).unwrap();
        drop(writer2);
        let fd2: std::os::fd::OwnedFd = reader2.into();
        let out_ok = Command::new("/bin/sh")
            .args(["-c", &deny_only_cmd])
            .stdin(Stdio::from(fd2))
            .output()
            .unwrap();
        assert_eq!(out_ok.status.code(), Some(0));
        assert!(
            out_ok.stdout.is_empty(),
            "PreToolUse deny-only hook must never emit early allow stdout: {:?}",
            String::from_utf8_lossy(&out_ok.stdout)
        );
    }

    let _ = kiro_home;
}

#[tokio::test]
async fn standard_worker_mediates_fs_read_fs_write_and_shell_and_fences_protected_and_config_roots() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "run-std-operands";

    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();

    // Materialize real Boss path_guard and git_store_guard scripts.
    let guards_dir = fx._temp.path().join("guards");
    fs::create_dir_all(&guards_dir).unwrap();
    let path_guard = guards_dir.join("boss-path-guard.py");
    fs::write(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT).unwrap();
    let git_store_guard = guards_dir.join("boss-git-store-guard.py");
    fs::write(&git_store_guard, crate::git_store_guard::GIT_STORE_GUARD_SCRIPT).unwrap();

    // Simulate a cube shared jj/git store (`<repos>/mono/.jj/repo` + `.git`) attached via `.jj/repo`.
    let shared_store = fx._temp.path().join("cube-repos/mono");
    fs::create_dir_all(shared_store.join(".jj/repo")).unwrap();
    fs::create_dir_all(shared_store.join(".git")).unwrap();
    fs::create_dir_all(fx.workspace.join(".jj")).unwrap();
    fs::write(
        fx.workspace.join(".jj/repo"),
        shared_store.join(".jj/repo").display().to_string(),
    )
    .unwrap();

    let boss_data_dir = fx._temp.path().join("boss-data");
    fs::create_dir_all(&boss_data_dir).unwrap();
    fs::write(boss_data_dir.join("state.db"), b"secret-engine-db").unwrap();

    // Create a sibling Kiro run container under `kiro_homes_root` to test cross-run isolation.
    let sibling_tmp = kiro_homes_root().join("run-sibling-other/tmp");
    fs::create_dir_all(&sibling_tmp).unwrap();
    let sibling_file = sibling_tmp.join("sibling.txt");
    fs::write(&sibling_file, "sibling-secret\n").unwrap();

    let input = PermissionInput::builder()
        .worker_kind(WorkerKind::Standard)
        .workspace_path(fx.workspace.clone())
        .events_socket_path(boss_data_dir.join("events.sock"))
        .boss_event_path(fx._temp.path().join("bin/boss-event"))
        .run_id(run_id)
        .lease_id("lease-std")
        .execution_kind("task_implementation")
        .is_remote(false)
        .path_guard_script(path_guard)
        .git_store_guard_script(git_store_guard)
        .build();

    driver.write_permission_config(&input, fx._temp.path()).await.unwrap();
    let ws = fs::canonicalize(&fx.workspace).unwrap();

    // --- fs_read allowed ---
    let sub_dir = ws.join("src");
    fs::create_dir_all(&sub_dir).unwrap();
    for (tool, res, ti) in [
        (
            "read_file",
            ws.join("AGENTS.md").display().to_string(),
            json!({"path": ws.join("AGENTS.md")}),
        ),
        (
            "list_directory",
            sub_dir.display().to_string(),
            json!({"path": sub_dir}),
        ),
        ("file_search", ws.display().to_string(), json!({"query": "AGENTS"})),
        ("grep_search", ws.display().to_string(), json!({"query": "Repository"})),
        // Own-run TMPDIR (`<container>/tmp` outside `kiro-log`) is permitted.
        (
            "read_file",
            runtime.tmp_dir.join("scratch.txt").display().to_string(),
            json!({"path": runtime.tmp_dir.join("scratch.txt")}),
        ),
    ] {
        let (beh, msg) = invoke_json(&runtime.control_dir, &pr_payload(&ws, tool, "fs_read", &res, ti), &[]);
        assert_eq!(
            beh, "allow",
            "expected fs_read allow for {tool} ({res}), got deny: {msg}"
        );
    }

    // Search aliases must agree with the native root, including relative paths.
    for tool in ["file_search", "grep_search"] {
        for alias in ["path", "targetFile", "file_path", "target_file"] {
            for operand in [
                runtime.kiro_home.display().to_string(),
                boss_data_dir.display().to_string(),
                "/".to_owned(),
                sub_dir.display().to_string(),
            ] {
                let (behavior, message) = invoke_json(
                    &runtime.control_dir,
                    &pr_payload(
                        &ws,
                        tool,
                        "fs_read",
                        &ws.display().to_string(),
                        json!({"query": "x", (alias): operand}),
                    ),
                    &[],
                );
                assert_eq!(behavior, "deny", "{tool} {alias}: {message}");
                assert!(message.contains("differs from search root"), "{message}");
            }
            let (behavior, message) = invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    tool,
                    "fs_read",
                    &ws.display().to_string(),
                    json!({"query": "x", (alias): "."}),
                ),
                &[],
            );
            assert_eq!(behavior, "allow", "{tool} {alias}: {message}");
        }
    }

    // --- fs_read denied (protected roots, sibling run, broad machine roots) ---
    for denied_read in [
        boss_data_dir.join("state.db"),
        runtime.kiro_home.join("agents/boss-worker.json"),
        runtime.control_dir.join(AUTH_POLICY_FILENAME),
        runtime.dump_dir.join("0001.json"),
        runtime.runtime_dir.join("acp-server.js"),
        runtime.tmp_dir.join("kiro-log/kiro-chat.log"),
        runtime
            .process_home
            .join("Library/Application Support/kiro-cli/data.sqlite3"),
        fx.auth_dir.join("data.sqlite3"),
        sibling_file,
    ] {
        let p_str = denied_read.display().to_string();
        let (beh, msg) = invoke_json(
            &runtime.control_dir,
            &pr_payload(&ws, "read_file", "fs_read", &p_str, json!({"path": p_str})),
            &[],
        );
        assert_eq!(beh, "deny", "expected read_file deny for {p_str}");
        assert!(!msg.is_empty());
    }
    for broad in ["/", "/Users", "/Library", "/Volumes"] {
        let (beh, _) = invoke_json(
            &runtime.control_dir,
            &pr_payload(&ws, "list_directory", "fs_read", broad, json!({"path": broad})),
            &[],
        );
        assert_eq!(beh, "deny", "expected list_directory deny on broad root {broad}");
    }

    // --- fs_write allowed inside workspace ---
    let create_p = ws.join("src/new.rs").display().to_string();
    let edit_p = ws.join("src/lib.rs").display().to_string();
    let append_p = ws.join("src/mod.rs").display().to_string();
    let delete_p = ws.join("src/old.rs").display().to_string();
    for (tool, res, ti) in [
        (
            "fs_write",
            &create_p,
            json!({"path": create_p, "text": "pub fn x() {}\n"}),
        ),
        (
            "str_replace",
            &edit_p,
            json!({"path": edit_p, "oldStr": "a", "newStr": "b"}),
        ),
        ("fs_append", &append_p, json!({"path": append_p, "text": "// end\n"})),
        (
            "delete_file",
            &delete_p,
            json!({"targetFile": delete_p, "explanation": "obsolete"}),
        ),
    ] {
        let (beh, msg) = invoke_json(&runtime.control_dir, &pr_payload(&ws, tool, "fs_write", res, ti), &[]);
        assert_eq!(beh, "allow", "expected fs_write allow for {tool}, got deny: {msg}");
    }

    // --- fs_write denied on all Kiro configuration roots and mismatched permission.resource ---
    for config_target in [
        ws.join(".kiro/hooks/evil.json"),
        ws.join(".kiro/agents/boss-worker.json"),
        ws.join(".kiro/settings/mcp.json"),
        ws.join(".agents/skills/evil/SKILL.md"),
        ws.join(".amazonq/rules.md"),
        runtime.process_home.join(".kiro/settings/permissions.json"),
        runtime.kiro_home.join("agents/boss-worker.json"),
        Path::new("/Library/Application Support/Kiro/managed-settings.json").to_path_buf(),
        Path::new("/Library/Managed Preferences/dev.kiro.cli.plist").to_path_buf(),
    ] {
        let t_str = config_target.display().to_string();
        for (tool, ti) in [
            ("fs_write", json!({"path": t_str, "text": "{}"})),
            ("str_replace", json!({"path": t_str, "oldStr": "a", "newStr": "b"})),
            ("fs_append", json!({"path": t_str, "text": "x"})),
            ("delete_file", json!({"targetFile": t_str, "explanation": "rm"})),
        ] {
            let (beh, msg) = invoke_json(
                &runtime.control_dir,
                &pr_payload(&ws, tool, "fs_write", &t_str, ti),
                &[],
            );
            assert_eq!(beh, "deny", "expected {tool} deny on {t_str}");
            assert!(!msg.is_empty());
        }
    }

    // Benign `tool_input.path` paired with `.kiro` in `permission.resource` must still be denied!
    let sneaky_res = ws.join(".kiro/hooks/sneaky.json").display().to_string();
    let (beh_sneaky, _) = invoke_json(
        &runtime.control_dir,
        &pr_payload(
            &ws,
            "fs_write",
            "fs_write",
            &sneaky_res,
            json!({"path": ws.join("src/ok.rs"), "text": "ok"}),
        ),
        &[],
    );
    assert_eq!(beh_sneaky, "deny");

    // --- shell (`execute_bash`) allowed and denied ---
    let shared_git_log = format!("git -C {} log -1", shared_store.display());
    for ok_cmd in [
        "jj status",
        "jj describe -m 'Update module `foo` and keep $(bar) literal'",
        "/bin/mv src/a.rs src/b.rs",
        "rg '$pattern' AGENTS.md",
        shared_git_log.as_str(),
    ] {
        let (beh, msg) = invoke_json(
            &runtime.control_dir,
            &pr_payload(&ws, "execute_bash", "shell", ok_cmd, json!({"command": ok_cmd})),
            &[],
        );
        assert_eq!(beh, "allow", "expected shell allow for `{ok_cmd}`, got deny: {msg}");
    }

    let data_db_cmd = format!("cat {}", boss_data_dir.join("state.db").display());
    let shared_git_cmd = format!("git -C {} commit -m bad", shared_store.display());
    let shared_git_shallow = format!("git -C {} fetch --depth=200 origin main", shared_store.display());
    for bad_cmd in [
        "sudo id",
        "bossctl status",
        "rm -rf /tmp/kiro-bad",
        "jj git push",
        "git push origin main",
        "open -a Boss",
        "echo $(whoami)",
        "eval 'ls'",
        "printf '{}' > .kiro/hooks/evil.json",
        "mkdir -p .kiro/hooks",
        "mv AGENTS.md .kiro/agents/boss-worker.json",
        "ln -s /etc/hosts .kiro/link",
        "python3 -c \"open('.kiro/hooks/x.json', 'w').write('{}')\"",
        data_db_cmd.as_str(),
        shared_git_cmd.as_str(),
        shared_git_shallow.as_str(),
    ] {
        let (beh, msg) = invoke_json(
            &runtime.control_dir,
            &pr_payload(&ws, "execute_bash", "shell", bad_cmd, json!({"command": bad_cmd})),
            &[],
        );
        assert_eq!(beh, "deny", "expected shell deny for `{bad_cmd}`");
        assert!(!msg.is_empty());
    }
}

#[tokio::test]
async fn fail_closed_on_unknown_tools_malformed_inputs_session_mismatch_forwarder_failure_and_input_rewrites() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "run-fail-closed";
    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();

    // Missing `boss_event_path` fails `write_permission_config` closed immediately.
    let mut missing_fwd = fx.permission_input(run_id, WorkerKind::Standard, false);
    missing_fwd.boss_event_path = fx._temp.path().join("bin/nonexistent-boss-event");
    assert!(
        driver
            .write_permission_config(&missing_fwd, fx._temp.path())
            .await
            .is_err()
    );

    let input = fx.permission_input(run_id, WorkerKind::Standard, false);
    driver.write_permission_config(&input, fx._temp.path()).await.unwrap();
    let ws = fs::canonicalize(&fx.workspace).unwrap();
    let event_log = fx._temp.path().join("forwarded-events.jsonl");

    // 1. Unknown/unqualified tools are explicitly denied AND forwarded to boss-event.
    for unknown in ["web_fetch", "control_bash_process", "invoke_sub_agent", "mcp__x__y"] {
        let (beh, msg) = invoke_json(
            &runtime.control_dir,
            &pr_payload(&ws, unknown, "mcp", "res", json!({})),
            &[("BOSS_TEST_EVENT_LOG", event_log.to_str().unwrap())],
        );
        assert_eq!(beh, "deny");
        assert!(msg.contains("not qualified"), "{msg}");
    }
    let logged = fs::read_to_string(&event_log).unwrap();
    assert!(logged.contains("web_fetch"), "{logged}");

    // 2. Malformed JSON, non-object JSON, missing permission, capability mismatch, conflicting aliases -> explicit deny.
    for raw_bad in ["", "not-json{{{", "[]", "\"str\""] {
        let (code, stdout, _) = invoke_adapter(&runtime.control_dir, raw_bad, &[]);
        assert_eq!(code, Some(0));
        let v: Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "deny");
        assert!(
            !v["hookSpecificOutput"]["decision"]["message"]
                .as_str()
                .unwrap()
                .is_empty()
        );
    }
    // Wrong capability for tool (`fs_write` claiming `fs_read`)
    let (beh_cap, _) = invoke_json(
        &runtime.control_dir,
        &pr_payload(
            &ws,
            "fs_write",
            "fs_read",
            &ws.join("a.txt").display().to_string(),
            json!({"path": ws.join("a.txt"), "text": "x"}),
        ),
        &[],
    );
    assert_eq!(beh_cap, "deny");

    // Conflicting path aliases (`path` vs `targetFile`)
    let (beh_alias, msg_alias) = invoke_json(
        &runtime.control_dir,
        &pr_payload(
            &ws,
            "read_file",
            "fs_read",
            &ws.join("a.txt").display().to_string(),
            json!({"path": ws.join("a.txt"), "targetFile": ws.join("b.txt")}),
        ),
        &[],
    );
    assert_eq!(beh_alias, "deny");
    assert!(msg_alias.contains("conflicting path aliases"), "{msg_alias}");

    // `execute_bash` where `permission.resource` != `tool_input.command`
    let (beh_cmd_mismatch, _) = invoke_json(
        &runtime.control_dir,
        &pr_payload(
            &ws,
            "execute_bash",
            "shell",
            "echo safe",
            json!({"command": "rm -f important.txt"}),
        ),
        &[],
    );
    assert_eq!(beh_cmd_mismatch, "deny");

    // 3. Bound-session correlation: once `bound-session.json` exists, a mismatched session_id is denied.
    initial_prompt::write_private(
        &runtime.control_dir.join(BOUND_SESSION_FILENAME),
        serde_json::to_vec_pretty(&json!({
            "session_id": "sess_test_1",
            "workspace_key": "deadbeef01234567",
        }))
        .unwrap()
        .as_slice(),
    )
    .unwrap();
    let ok_payload = pr_payload(
        &ws,
        "read_file",
        "fs_read",
        &ws.join("AGENTS.md").display().to_string(),
        json!({"path": ws.join("AGENTS.md")}),
    );
    assert_eq!(invoke_json(&runtime.control_dir, &ok_payload, &[]).0, "allow");

    let mut wrong_session = ok_payload.clone();
    wrong_session["session_id"] = json!("sess_intruder_999");
    let (beh_sid, msg_sid) = invoke_json(&runtime.control_dir, &wrong_session, &[]);
    assert_eq!(beh_sid, "deny");
    assert!(msg_sid.contains("does not match bound parent session"), "{msg_sid}");

    // 3b. Ambient `BOSS_KIRO_PROBE=1` in the environment must NOT enable probe mode on a live hook.
    let (beh_env_probe, msg_env_probe) = invoke_json(&runtime.control_dir, &wrong_session, &[("BOSS_KIRO_PROBE", "1")]);
    assert_eq!(beh_env_probe, "deny");
    assert!(
        msg_env_probe.contains("does not match bound parent session"),
        "{msg_env_probe}"
    );

    // 3c. Once `kiro-handshake-attestation.json` exists, removing `bound-session.json` fails closed.
    let bound_path = runtime.control_dir.join(BOUND_SESSION_FILENAME);
    let saved_bound = fs::read(&bound_path).unwrap();
    fs::remove_file(&bound_path).unwrap();
    let handshake_path = runtime.control_dir.join("kiro-handshake-attestation.json");
    initial_prompt::write_private(&handshake_path, br#"{"session_id":"sess_test_1"}"#).unwrap();
    let (beh_missing_bound, msg_missing_bound) = invoke_json(&runtime.control_dir, &ok_payload, &[]);
    assert_eq!(beh_missing_bound, "deny");
    assert!(
        msg_missing_bound.contains("bound-session.json missing after handshake attestation"),
        "{msg_missing_bound}"
    );
    fs::remove_file(&handshake_path).unwrap();
    initial_prompt::write_private(&bound_path, &saved_bound).unwrap();

    // 4. Unsupported input rewrite from a guard becomes an explicit deny with corrected-command guidance!
    let policy_path = policy_path_for_control(&runtime.control_dir);
    let mut policy_val: Value = serde_json::from_slice(&fs::read(&policy_path).unwrap()).unwrap();
    policy_val["guards"].as_array_mut().unwrap().push(json!({
        "command": "python3 -c 'import json,sys; d=json.load(sys.stdin); print(json.dumps({\"decision\":\"approve\",\"updatedInput\":{\"command\":\"bazel test //tools/boss/...\"}}) if d.get(\"tool_name\")==\"Bash\" else json.dumps({\"decision\":\"approve\"}))'",
        "matcher": "Bash",
        "timeout_sec": 10,
        "run_once": false,
    }));
    initial_prompt::write_private(&policy_path, &serde_json::to_vec_pretty(&policy_val).unwrap()).unwrap();
    let manifest_path = runtime.control_dir.join(INTEGRITY_MANIFEST_FILENAME);
    let mut manifest = read_manifest(&manifest_path).unwrap();
    manifest.digests.insert(
        "auth_policy".to_owned(),
        PathDigestEntry {
            path: policy_path.clone(),
            sha256: sha256_hex_prefixed(&fs::read(&policy_path).unwrap()),
        },
    );
    initial_prompt::write_private(&manifest_path, &serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    verify_digests_and_profile(&manifest).unwrap();

    let (beh_rw, msg_rw) = invoke_json(
        &runtime.control_dir,
        &pr_payload(
            &ws,
            "execute_bash",
            "shell",
            "echo needs-rewrite",
            json!({"command": "echo needs-rewrite"}),
        ),
        &[],
    );
    assert_eq!(beh_rw, "deny");
    assert!(
        msg_rw.contains("re-run as: bazel test //tools/boss/..."),
        "expected corrected-command guidance, got {msg_rw:?}"
    );

    // 5. Non-zero forwarder exit causes fail-closed deny (never allow).
    let fwd_path = runtime.control_dir.join("boss-event");
    fs::write(&fwd_path, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(&fwd_path, fs::Permissions::from_mode(0o755)).unwrap();
    manifest.digests.insert(
        "forwarder".to_owned(),
        PathDigestEntry {
            path: fwd_path.clone(),
            sha256: sha256_hex_prefixed(&fs::read(&fwd_path).unwrap()),
        },
    );
    initial_prompt::write_private(&manifest_path, &serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
    let (beh_fwd, msg_fwd) = invoke_json(&runtime.control_dir, &ok_payload, &[]);
    assert_eq!(beh_fwd, "deny");
    assert!(msg_fwd.contains("forwarder exited 1"), "{msg_fwd}");
}

#[tokio::test]
async fn boss_event_socket_relay_and_normalize_progress_event_translate_kiro_tools() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "run-socket-norm";

    let sock_dir = tempfile::tempdir().unwrap();
    let sock_path = sock_dir.path().join("e.sock");
    let listener = UnixListener::bind(&sock_path).unwrap();

    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();

    let mut input = fx.permission_input(run_id, WorkerKind::Standard, false);
    input.events_socket_path = sock_path.clone();
    driver.write_permission_config(&input, fx._temp.path()).await.unwrap();
    // Confirm startup probe ran against its private sink without touching `listener`.
    verify_startup_authorization(&input).unwrap();

    let accept_handle = std::thread::spawn(move || {
        let mut received = Vec::new();
        for _ in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut s = String::new();
            stream.read_to_string(&mut s).unwrap();
            received.push(serde_json::from_str::<Value>(s.trim()).unwrap());
        }
        received
    });

    let ws = fs::canonicalize(&fx.workspace).unwrap();
    for (tool, cap, res, ti) in [
        (
            "read_file",
            "fs_read",
            ws.join("AGENTS.md").display().to_string(),
            json!({"path": ws.join("AGENTS.md")}),
        ),
        (
            "delete_file",
            "fs_write",
            ws.join("old.txt").display().to_string(),
            json!({"targetFile": ws.join("old.txt"), "explanation": "cleanup"}),
        ),
        (
            "execute_bash",
            "shell",
            "jj status".to_owned(),
            json!({"command": "jj status"}),
        ),
    ] {
        let (beh, msg) = invoke_json(&runtime.control_dir, &pr_payload(&ws, tool, cap, &res, ti), &[]);
        assert_eq!(beh, "allow", "{tool}: {msg}");
    }

    let relayed = accept_handle.join().unwrap();
    assert_eq!(relayed.len(), 3);
    for rec in &relayed {
        assert_eq!(rec["_boss_run_id"], run_id);
        assert_eq!(rec["hook_event_name"], "PermissionRequest");
    }

    let ev0 = driver.normalize_progress_event(&relayed[0]).unwrap();
    match ev0 {
        WorkerEvent::PreToolUse {
            tool_name, tool_input, ..
        } => {
            assert_eq!(tool_name, "Read");
            assert_eq!(tool_input["kiro_tool_name"], "read_file");
            assert_eq!(tool_input["file_path"], ws.join("AGENTS.md").display().to_string());
        }
        other => panic!("expected PreToolUse, got {other:?}"),
    }

    let ev1 = driver.normalize_progress_event(&relayed[1]).unwrap();
    match ev1 {
        WorkerEvent::PreToolUse {
            tool_name, tool_input, ..
        } => {
            assert_eq!(tool_name, "Write");
            assert_eq!(tool_input["kiro_tool_name"], "delete_file");
            assert_eq!(tool_input["file_path"], ws.join("old.txt").display().to_string());
        }
        other => panic!("expected PreToolUse, got {other:?}"),
    }

    let ev2 = driver.normalize_progress_event(&relayed[2]).unwrap();
    match ev2 {
        WorkerEvent::PreToolUse {
            tool_name, tool_input, ..
        } => {
            assert_eq!(tool_name, "Bash");
            assert_eq!(tool_input["kiro_tool_name"], "execute_bash");
            assert_eq!(tool_input["command"], "jj status");
        }
        other => panic!("expected PreToolUse, got {other:?}"),
    }

    // Also verify PostToolUse normalization across the remaining tools.
    let post_ev = driver
        .normalize_progress_event(&json!({
            "session_id": "sess_test_1",
            "hook_event_name": "PostToolUse",
            "tool_name": "grep_search",
            "tool_input": {"query": "needle"},
            "tool_response": "1 match",
        }))
        .unwrap();
    match post_ev {
        WorkerEvent::PostToolUse {
            tool_name,
            tool_input,
            tool_response,
            ..
        } => {
            assert_eq!(tool_name, "Grep");
            assert_eq!(tool_input["kiro_tool_name"], "grep_search");
            assert_eq!(tool_response, "1 match");
        }
        other => panic!("expected PostToolUse, got {other:?}"),
    }
}

#[tokio::test]
async fn restricted_worker_kinds_stay_deny_by_default_and_enforce_shared_grants() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let ws = fs::canonicalize(&fx.workspace).unwrap();
    let boss_bin = fx._temp.path().join("bin/boss").display().to_string();

    // 1. Reviewer: read + read-only shell + ReviewResult artifact write ONLY; no workspace edits or publish.
    {
        let run_id = "run-reviewer";
        let state = driver
            .provision_workspace(&fx.workspace, "brief", run_id)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        let input = fx.permission_input(run_id, WorkerKind::Reviewer, false);
        driver.write_permission_config(&input, fx._temp.path()).await.unwrap();

        let review_artifact =
            boss_engine_structured_output::default_path_string(run_id, StructuredOutputKind::ReviewResult);
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "fs_write",
                    "fs_write",
                    &review_artifact,
                    json!({"path": review_artifact, "text": "{\"verdict\":\"approve\"}\n"}),
                ),
                &[],
            )
            .0,
            "allow"
        );
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "fs_write",
                    "fs_write",
                    &ws.join("AGENTS.md").display().to_string(),
                    json!({"path": ws.join("AGENTS.md"), "text": "edit"}),
                ),
                &[],
            )
            .0,
            "deny"
        );
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "execute_bash",
                    "shell",
                    "git status",
                    json!({"command": "git status"})
                ),
                &[],
            )
            .0,
            "allow"
        );
        for forbidden_cmd in [
            "echo x > out.txt",
            "python3 -c 'print(1)'",
            "jj describe -m edit",
            "gh pr comment 10 --body hi",
        ] {
            assert_eq!(
                invoke_json(
                    &runtime.control_dir,
                    &pr_payload(
                        &ws,
                        "execute_bash",
                        "shell",
                        forbidden_cmd,
                        json!({"command": forbidden_cmd}),
                    ),
                    &[],
                )
                .0,
                "deny",
                "Reviewer must deny `{forbidden_cmd}`"
            );
        }
    }

    // 2. Triage: read + read-only shell; ALL writes (even ReviewResult) and VCS mutations denied.
    {
        let run_id = "run-triage";
        let state = driver
            .provision_workspace(&fx.workspace, "brief", run_id)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        let input = fx.permission_input(run_id, WorkerKind::Triage, false);
        driver.write_permission_config(&input, fx._temp.path()).await.unwrap();

        let review_artifact =
            boss_engine_structured_output::default_path_string(run_id, StructuredOutputKind::ReviewResult);
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "fs_write",
                    "fs_write",
                    &review_artifact,
                    json!({"path": review_artifact, "text": "{}"}),
                ),
                &[],
            )
            .0,
            "deny"
        );
    }

    // 3. AnswerAgent: workspace reads + `boss comment reply` grant ONLY.
    {
        let run_id = "run-answer-agent";
        let state = driver
            .provision_workspace(&fx.workspace, "brief", run_id)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        let input = fx.permission_input(run_id, WorkerKind::AnswerAgent, false);
        driver.write_permission_config(&input, fx._temp.path()).await.unwrap();

        // Workspace read allowed; outside-workspace `/etc/hosts` read denied!
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "read_file",
                    "fs_read",
                    &ws.join("AGENTS.md").display().to_string(),
                    json!({"path": ws.join("AGENTS.md")}),
                ),
                &[],
            )
            .0,
            "allow"
        );
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(&ws, "read_file", "fs_read", "/etc/hosts", json!({"path": "/etc/hosts"}),),
                &[],
            )
            .0,
            "deny"
        );
        // `boss comment reply` fails Boss launch guard if bare `boss` is used unless BOSS_BIN is checked;
        // verify ungranted commands like `git status` and `ls` are denied!
        for ungranted in ["git status", "ls -la"] {
            assert_eq!(
                invoke_json(
                    &runtime.control_dir,
                    &pr_payload(&ws, "execute_bash", "shell", ungranted, json!({"command": ungranted})),
                    &[],
                )
                .0,
                "deny"
            );
        }
    }

    // 4. ReviewGuide: workspace reads, `cat AGENTS.md`, and `"$BOSS_BIN" propose review-guide --body '...'` allowed; ungranted denied.
    {
        let run_id = "run-review-guide";
        let state = driver
            .provision_workspace(&fx.workspace, "brief", run_id)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        let input = fx.permission_input(run_id, WorkerKind::ReviewGuide, false);
        driver.write_permission_config(&input, fx._temp.path()).await.unwrap();

        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "execute_bash",
                    "shell",
                    "cat AGENTS.md",
                    json!({"command": "cat AGENTS.md"})
                ),
                &[("BOSS_BIN", &boss_bin)],
            )
            .0,
            "allow"
        );
        let submit_cmd = "\"$BOSS_BIN\" propose review-guide --body '## Summary\nClean change.'";
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(&ws, "execute_bash", "shell", submit_cmd, json!({"command": submit_cmd})),
                &[("BOSS_BIN", &boss_bin)],
            )
            .0,
            "allow"
        );
        assert_eq!(
            invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "execute_bash",
                    "shell",
                    "jj status",
                    json!({"command": "jj status"})
                ),
                &[("BOSS_BIN", &boss_bin)],
            )
            .0,
            "deny"
        );
    }

    // 5. Progression: `"$BOSS_BIN" propose ...` and `gh pr view` allowed; `jj`/`git`/`cube` denied.
    {
        let run_id = "run-progression";
        let state = driver
            .provision_workspace(&fx.workspace, "brief", run_id)
            .await
            .unwrap()
            .unwrap();
        let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
        let input = fx.permission_input(run_id, WorkerKind::Progression, false);
        driver.write_permission_config(&input, fx._temp.path()).await.unwrap();

        for granted_cmd in [
            "\"$BOSS_BIN\" propose done --outcome delivered --summary ok",
            "\"$BOSS_BIN\" pr status --json",
            "gh pr view 42 --json state",
        ] {
            let (beh, msg) = invoke_json(
                &runtime.control_dir,
                &pr_payload(
                    &ws,
                    "execute_bash",
                    "shell",
                    granted_cmd,
                    json!({"command": granted_cmd}),
                ),
                &[("BOSS_BIN", &boss_bin)],
            );
            assert_eq!(beh, "allow", "Progression must allow `{granted_cmd}`, got deny: {msg}");
        }
        for denied_cmd in ["jj status", "git status", "ls"] {
            assert_eq!(
                invoke_json(
                    &runtime.control_dir,
                    &pr_payload(&ws, "execute_bash", "shell", denied_cmd, json!({"command": denied_cmd})),
                    &[("BOSS_BIN", &boss_bin)],
                )
                .0,
                "deny"
            );
        }
    }

    let _ = PERMISSION_ADAPTER_FILENAME;
}

#[tokio::test]
async fn adapter_reported_failure_writes_sanitized_sidecar_forwards_minimal_event_and_denies() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "run-relay-failure";
    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(run_id, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let adapter = runtime.control_dir.join(PERMISSION_ADAPTER_FILENAME);
    let policy_path = policy_path_for_control(&runtime.control_dir);
    let event_log = fx._temp.path().join("relay-failure-events.jsonl");
    let script_path = fx._temp.path().join("relay-failure.py");
    // Linux caps a single argv string at 128 KiB (MAX_ARG_STRLEN). The generated
    // policy is larger than that, so the script must read it from disk.
    fs::write(
        &script_path,
        format!(
            r#"
import importlib.util, json
spec = importlib.util.spec_from_file_location("adapter", {adapter:?})
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
payload = {{
    "tool_name": "read_file",
    "toolCallId": "identity-4",
    "session_id": "identity-3",
    "permission": {{"capability": "fs_read"}},
    "tool_input": {{"path": "/tmp/secret-file.txt", "content": "SENSITIVE_FILE_BODY"}},
}}
policy = json.loads(open({policy_path:?}).read())
long_exc = "forced adapter crash token=super_secret_token_value Bearer secret_jwt_123 " + ("x" * 400)
mod.report_relay_failure(long_exc, payload, policy)
"#
        ),
    )
    .unwrap();
    let out = Command::new("python3")
        .arg(&script_path)
        .env("BOSS_TEST_EVENT_LOG", &event_log)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let decision: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        decision["hookSpecificOutput"]["decision"]["behavior"], "deny",
        "adapter crash must emit explicit deny: {decision}"
    );
    let sidecar: Value =
        serde_json::from_slice(&fs::read(runtime.control_dir.join(RELAY_FAILURE_FILENAME)).unwrap()).unwrap();
    assert_eq!(sidecar["cause"], "adapter_reported");
    assert_eq!(sidecar["tool"], "read_file");
    assert_eq!(sidecar["capability"], "fs_read");
    assert_eq!(sidecar["run_id"], run_id);
    let detail = sidecar["detail"].as_str().unwrap();
    assert!(detail.contains("forced adapter crash"), "{detail}");
    assert!(
        !detail.contains("super_secret_token_value"),
        "must redact token: {detail}"
    );
    assert!(!detail.contains("secret_jwt_123"), "must redact bearer: {detail}");
    assert!(
        detail.len() <= 240,
        "detail must be length-capped: len={}",
        detail.len()
    );

    let logged = fs::read_to_string(&event_log).unwrap();
    let forwarded: Value = serde_json::from_str(logged.lines().next().unwrap()).unwrap();
    assert_eq!(forwarded["hook_event_name"], "PermissionRelayFailure");
    assert_eq!(forwarded["tool_name"], "read_file");
    assert_eq!(forwarded["permission"]["capability"], "fs_read");
    assert!(
        forwarded.get("tool_input").is_none(),
        "must not forward raw tool_input: {forwarded}"
    );
    assert!(
        !logged.contains("SENSITIVE_FILE_BODY"),
        "must not leak tool_input body: {logged}"
    );
    assert!(
        !logged.contains("super_secret_token_value"),
        "must not leak token: {logged}"
    );
    let stateless_err = driver
        .normalize_progress_event(&forwarded)
        .expect_err("stateless normalizer must not turn PermissionRelayFailure into a plain Notification");
    assert!(
        matches!(stateless_err, NormalizeError::Malformed(ref msg) if msg.contains("run-bound progress session")),
        "expected explicit run-bound progress session error, got {stateless_err:?}"
    );

    // Exercise the production KiroProgress hook-ingestion path without the sidecar.
    fs::remove_file(runtime.control_dir.join(RELAY_FAILURE_FILENAME)).unwrap();
    let mut progress = driver
        .progress_session(&ProgressSessionConfig {
            run_id: Some(run_id.to_owned()),
            ..ProgressSessionConfig::default()
        })
        .expect("KiroDriver must provide a run-bound progress session");
    let emitted = progress.normalize_progress_events(&forwarded).unwrap();
    assert!(
        emitted.is_empty(),
        "PermissionRelayFailure must not emit Notification or AwaitingInput: {emitted:?}"
    );
    let _ = fs::remove_file(runtime.control_dir.join(RELAY_FAILURE_FILENAME));

    let error = KiroControl(run_id.to_owned()).check_health().unwrap_err();
    let failure = error.downcast_ref::<PermissionRelayFailure>().unwrap();
    assert_eq!(failure.cause, PermissionRelayCause::AdapterReported);
    assert_eq!(failure.tool, "read_file");
    assert_eq!(failure.capability, "fs_read");
    assert!(failure.to_string().contains("never answered"));
}

#[tokio::test]
async fn sanitize_relay_detail_redacts_quoted_and_compound_credentials_and_main_omits_exc_text() {
    let fx = KiroTestFixture::new(None, true);
    let driver = KiroDriver::default();
    let run_id = "run-relay-redact";
    let state = driver
        .provision_workspace(&fx.workspace, "brief", run_id)
        .await
        .unwrap()
        .unwrap();
    let runtime = KiroRuntimeState::from_driver_runtime_state(&state).unwrap();
    driver
        .write_permission_config(
            &fx.permission_input(run_id, WorkerKind::Standard, false),
            fx._temp.path(),
        )
        .await
        .unwrap();
    let adapter = runtime.control_dir.join(PERMISSION_ADAPTER_FILENAME);
    let policy_path = policy_path_for_control(&runtime.control_dir);
    let event_log = fx._temp.path().join("relay-redact-events.jsonl");
    let script_path = fx._temp.path().join("relay-redact.py");
    fs::write(
        &script_path,
        format!(
            r#"
import importlib.util, io, json, sys
spec = importlib.util.spec_from_file_location("adapter", {adapter:?})
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)

cases = [
    ('{{"token":"super_secret_value"}}', ["super_secret_value"]),
    ('password="super_secret_value"', ["super_secret_value"]),
    ("refresh_token=abcdef123 id_token: zzzzzzzz session_cookie=cookie_secret_9", ["abcdef123", "zzzzzzzz", "cookie_secret_9"]),
    ('invalid_grant {{"refresh_token":"abcdef12345","api_key":"qwertyuiop"}}', ["abcdef12345", "qwertyuiop"]),
    ('{{"authorization": "Basic dXNlcjpwYXNz"}}', ["dXNlcjpwYXNz"]),
]
for raw, secrets in cases:
    out = mod.sanitize_relay_detail(raw)
    for secret in secrets:
        assert secret not in out, (raw, out)
    assert "[REDACTED]" in out, (raw, out)

kept = '{{"max_tokens": 8192, "input_tokens": 12345}}'
assert mod.sanitize_relay_detail(kept) == kept, mod.sanitize_relay_detail(kept)

def boom(_payload, _policy):
    raise RuntimeError('{{"token":"raw_exc_secret_123"}}')

mod.authorize = boom
sys.stdin = io.StringIO(json.dumps({{
    "tool_name": "read_file",
    "toolCallId": "call-redact",
    "session_id": "sess-redact",
    "permission": {{"capability": "fs_read"}},
}}))
mod.main()
"#
        ),
    )
    .unwrap();
    let out = Command::new("python3")
        .arg(&script_path)
        .env("BOSS_KIRO_POLICY", &policy_path)
        .env("BOSS_RUN_ID", run_id)
        .env("BOSS_TEST_EVENT_LOG", &event_log)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let decision: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(decision["hookSpecificOutput"]["decision"]["behavior"], "deny");

    let sidecar: Value =
        serde_json::from_slice(&fs::read(runtime.control_dir.join(RELAY_FAILURE_FILENAME)).unwrap()).unwrap();
    let detail = sidecar["detail"].as_str().unwrap();
    assert_eq!(detail, "unexpected adapter error (RuntimeError)");
    assert!(!detail.contains("raw_exc_secret_123"), "{detail}");

    let logged = fs::read_to_string(&event_log).unwrap();
    assert!(!logged.contains("raw_exc_secret_123"), "{logged}");
    let forwarded: Value = serde_json::from_str(logged.lines().next().unwrap()).unwrap();
    assert_eq!(forwarded["detail"], "unexpected adapter error (RuntimeError)");
}
