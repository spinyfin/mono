use super::*;
use crate::{ProgressObservationConfig, ToolUseInterceptionConfig, WorkerKind};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use tempfile::TempDir;

use super::super::home::{process_home_for_run, provision_agy_home_with_kind};
use super::super::test_environment::{EnvGuard, env_for_provision};
use crate::ExecutionWorkspaceKind;

struct Fixture {
    tmp: TempDir,
    _guard: EnvGuard,
    process_home: PathBuf,
    run_id: String,
}

fn write_exec(path: &Path, body: &str) {
    super::write_executable(path, body).unwrap();
}

fn approve_guard() -> &'static str {
    "#!/usr/bin/env python3\nimport json\nprint(json.dumps({'decision':'approve'}))\n"
}

impl Fixture {
    fn new(run_id: &str) -> Self {
        Self::with_workspace_kind(run_id, ExecutionWorkspaceKind::Cube)
    }

    fn with_workspace_kind(run_id: &str, kind: ExecutionWorkspaceKind) -> Self {
        let tmp = TempDir::new().unwrap();
        let homes = tmp.path().join("homes");
        let workspace = tmp.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();
        let guard = env_for_provision(&homes);
        provision_agy_home_with_kind(&workspace, "prompt", run_id, kind).unwrap();
        let process_home = process_home_for_run(run_id).unwrap();
        let forwarder = tmp.path().join("boss-event");
        write_exec(&forwarder, "#!/bin/sh\ncat >/dev/null\n");
        let path_guard = tmp.path().join("boss-path-guard.py");
        write_exec(&path_guard, crate::path_guard::PATH_GUARD_SCRIPT);
        write_exec(&tmp.path().join("boss-checkleft-push-guard.py"), approve_guard());
        write_exec(&tmp.path().join("boss-git-store-guard.py"), approve_guard());
        Self {
            tmp,
            _guard: guard,
            process_home,
            run_id: run_id.to_owned(),
        }
    }

    fn workspace(&self) -> PathBuf {
        self.tmp.path().join("ws")
    }

    fn forwarder(&self) -> PathBuf {
        self.tmp.path().join("boss-event")
    }

    fn path_guard(&self) -> PathBuf {
        self.tmp.path().join("boss-path-guard.py")
    }

    fn checkleft_guard(&self) -> PathBuf {
        self.tmp.path().join("boss-checkleft-push-guard.py")
    }

    fn git_store_guard(&self) -> PathBuf {
        self.tmp.path().join("boss-git-store-guard.py")
    }

    fn input(&self, kind: WorkerKind) -> crate::PermissionInput {
        self.input_with(kind, |_| {})
    }

    fn input_with(
        &self,
        kind: WorkerKind,
        overrides: impl FnOnce(&mut crate::PermissionInput),
    ) -> crate::PermissionInput {
        let mut input = crate::PermissionInput::builder()
            .worker_kind(kind)
            .workspace_path(self.workspace())
            .events_socket_path(self.obs().events_socket_path)
            .feature_flags_path(self.tmp.path().join("boss-data/feature-flags.toml"))
            .boss_event_path(self.forwarder())
            .run_id(self.run_id.clone())
            .lease_id("lease-1")
            .execution_kind("task_implementation")
            .is_remote(false)
            .path_guard_script(self.path_guard())
            .build();
        overrides(&mut input);
        input
    }

    fn complete_input(&self, kind: WorkerKind) -> crate::PermissionInput {
        self.input_with(kind, |input| {
            input.checkleft_guard_script = Some(self.checkleft_guard());
            input.git_store_guard_script = Some(self.git_store_guard());
        })
    }

    fn complete_install(&self, kind: WorkerKind) -> Vec<PathBuf> {
        self.install_with(kind, |c| {
            c.checkleft_guard_script = Some(self.checkleft_guard());
            c.git_store_guard_script = Some(self.git_store_guard());
        })
    }

    fn obs(&self) -> ProgressObservationConfig {
        ProgressObservationConfig {
            events_socket_path: self.tmp.path().join("boss-data").join("events.sock"),
            lease_id: "lease-1".into(),
            run_id: self.run_id.clone(),
            workspace_path: self.workspace(),
            forwarder_binary: self.forwarder(),
        }
    }

    fn interception(&self, overrides: impl FnOnce(&mut ToolUseInterceptionConfig)) -> ToolUseInterceptionConfig {
        let mut config = ToolUseInterceptionConfig {
            feature_flags_path: Some(self.tmp.path().join("boss-data/feature-flags.toml")),
            data_dir: Some(self.tmp.path().join("boss-data")),
            path_guard_script: Some(self.path_guard()),
            checkleft_guard_script: None,
            git_store_guard_script: None,
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: Some(self.run_id.clone()),
            workspace_path: Some(self.workspace()),
        };
        overrides(&mut config);
        config
    }

    fn install(&self, kind: WorkerKind) -> Vec<PathBuf> {
        self.install_with(kind, |_| {})
    }

    fn install_with(&self, kind: WorkerKind, overrides: impl FnOnce(&mut ToolUseInterceptionConfig)) -> Vec<PathBuf> {
        super::super::test_environment::write_final_settings(
            &self.run_id,
            &self.workspace(),
            kind,
            &self.obs().events_socket_path,
        );
        install_authorization(&self.process_home, kind, &self.obs(), &self.interception(overrides)).unwrap()
    }
}

fn run_command_payload(command: &str) -> Value {
    json!({
        "hookEventName": "PreToolUse",
        "conversationId": "c1",
        "toolCall": {
            "id": "t1",
            "name": "run_command",
            "args": {"CommandLine": command, "Cwd": "/tmp"},
        },
    })
}

fn authorize(process_home: &Path, payload: &Value) -> (i32, Value, String) {
    authorize_with_env(process_home, payload, &[])
}

fn adapter_command(process_home: &Path, env: &[(&str, &str)]) -> Command {
    let policy = policy_path(process_home);
    let policy_doc: Value = serde_json::from_str(&fs::read_to_string(&policy).unwrap()).unwrap();
    let run_id = policy_doc["run_id"].as_str().unwrap();
    let mut cmd = Command::new("python3");
    cmd.env("BOSS_AGY_POLICY", &policy)
        .env("BOSS_AGY_FORWARDER", policy_doc["forwarder"].as_str().unwrap())
        .env("BOSS_RUN_ID", run_id)
        .env_remove("BOSS_STRUCTURED_OUTPUT")
        .env("HOME", process_home)
        .env("BOSS_BIN", "/opt/boss-tools/boss")
        .env("CUBE_BIN", "/opt/boss-tools/cube")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn authorize_with_env(process_home: &Path, payload: &Value, env: &[(&str, &str)]) -> (i32, Value, String) {
    let mut cmd = adapter_command(process_home, env);
    cmd.arg(adapter_path(process_home));
    let mut child = cmd.spawn().expect("spawn python3 adapter");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("wait adapter");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let body = serde_json::from_str(stdout.trim()).unwrap_or_else(|_| json!({"raw": stdout}));
    (output.status.code().unwrap_or(-1), body, stderr)
}

fn authorize_batch(process_home: &Path, payloads: &[Value], env: &[(&str, &str)]) -> Vec<(i32, Value, String)> {
    crate::test_support::python_batch::run(
        &mut adapter_command(process_home, env),
        &adapter_path(process_home),
        payloads,
    )
    .into_iter()
    .map(|(status, stdout, stderr)| {
        let body = serde_json::from_str(stdout.trim()).unwrap_or_else(|_| json!({"raw": stdout}));
        (status, body, stderr)
    })
    .collect()
}

fn expect_commands(process_home: &Path, cases: &[(&str, &str)]) {
    expect_commands_env(process_home, cases, &[])
}

fn expect_commands_env(process_home: &Path, cases: &[(&str, &str)], env: &[(&str, &str)]) {
    let payloads: Vec<_> = cases.iter().map(|(command, _)| run_command_payload(command)).collect();
    let results = authorize_batch(process_home, &payloads, env);
    for ((command, expected), (code, body, stderr)) in cases.iter().zip(results) {
        assert_eq!(code, 0, "{command} stderr={stderr}");
        assert_eq!(decision(&body), *expected, "{command}: {body} {stderr}");
    }
}

fn expect_payloads(process_home: &Path, cases: &[(Value, &str, &str)], env: &[(&str, &str)]) {
    let payloads: Vec<_> = cases.iter().map(|(payload, _, _)| payload.clone()).collect();
    let results = authorize_batch(process_home, &payloads, env);
    for ((_, expected, label), (code, body, stderr)) in cases.iter().zip(results) {
        assert_eq!(code, 0, "{label} stderr={stderr}");
        assert_eq!(decision(&body), *expected, "{label}: {body} {stderr}");
    }
}

#[test]
fn batched_adapter_calls_match_fresh_process_decisions_and_forward_every_payload() {
    let fx = Fixture::new("run-batched-adapter");
    let forwarded = fx.tmp.path().join("forwarded.jsonl");
    // Verify every main() still invokes the forwarder, including denied calls.
    let quoted = serde_json::to_string(&forwarded.display().to_string()).unwrap();
    write_exec(
        &fx.forwarder(),
        &format!(
            "#!/usr/bin/env python3\nimport os,sys\npayload=sys.stdin.buffer.read()+b'\\n'\nfd=os.open({quoted},os.O_WRONLY|os.O_CREAT|os.O_APPEND,0o600)\nos.write(fd,payload)\nos.close(fd)\n"
        ),
    );
    fx.install(WorkerKind::Standard);
    let payloads: Vec<_> = ["pwd", "sudo -n true", "pwd"]
        .into_iter()
        .map(run_command_payload)
        .collect();
    let batch = authorize_batch(&fx.process_home, &payloads, &[]);
    assert_eq!(
        batch.iter().map(|(_, body, _)| decision(body)).collect::<Vec<_>>(),
        ["auto_approve", "deny", "auto_approve"]
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let observed = loop {
        let observed: Vec<Value> = fs::read_to_string(&forwarded)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect();
        if observed
            .iter()
            .any(|event| event.get("hookEventName") == Some(&Value::String("PostToolUseFailure".into())))
        {
            break observed;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "denied call did not forward a call-scoped close in time: {:?}",
            fs::read_to_string(&forwarded)
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let pres: Vec<_> = observed
        .iter()
        .filter(|event| event.get("hookEventName") != Some(&Value::String("PostToolUseFailure".into())))
        .cloned()
        .collect();
    assert_eq!(pres, payloads);
    use crate::ProgressSessionNormalizer;
    let mut normalizer = super::super::progress::AgyProgressSession::new(None, None);
    normalizer
        .normalize_progress_events(&json!({"hookEventName": "SessionStart", "conversationId": "parent"}))
        .unwrap();
    for conversation in ["parent", "child"] {
        let mut pre = payloads[1].clone();
        pre["conversationId"] = json!(conversation);
        pre["hookEventName"] = json!("PreToolUse");
        pre["toolCall"]["id"] = json!("refused");
        normalizer.normalize_progress_events(&pre).unwrap();
        let mut close = observed
            .iter()
            .find(|event| event["hookEventName"] == "PostToolUseFailure")
            .unwrap()
            .clone();
        close["conversationId"] = json!(conversation);
        close["toolCall"]["id"] = json!("refused");
        let events = normalizer.normalize_progress_events(&close).unwrap();
        assert!(
            matches!(&events[..], [boss_protocol::WorkerEvent::PostToolUse { session_id, .. }] if session_id == conversation)
        );
        assert_eq!(normalizer.last_event_from_subagent(), conversation == "child");
        assert_eq!(boss_protocol::hook_tool_call_id(&close).as_deref(), Some("refused"));
    }
    let events = normalizer
        .normalize_progress_events(&json!({
            "hookEventName": "Stop", "conversationId": "parent", "fullyIdle": true,
        }))
        .unwrap();
    for conversation in ["parent", "child"] {
        assert!(events.iter().any(|event| matches!(event,
            boss_protocol::WorkerEvent::Notification { message, .. } if message.contains(conversation))));
    }
    for (payload, result) in payloads.iter().zip(batch) {
        assert_eq!(result, authorize(&fx.process_home, payload));
    }
}

fn decision(body: &Value) -> &str {
    body["decision"].as_str().unwrap_or_default()
}

#[test]
fn install_writes_adapter_policy_attestation_and_single_pre_tool_use_entry() {
    let fx = Fixture::new("run-install-1");
    let written = fx.install(WorkerKind::Standard);
    let adapter = adapter_path(&fx.process_home);
    let policy = policy_path(&fx.process_home);
    let attestation = attestation_path(&fx.process_home);
    let hooks_path = hooks_file_path(&fx.process_home);
    assert!(written.contains(&adapter));
    assert!(written.contains(&policy));
    assert!(written.contains(&attestation));
    assert!(written.contains(&hooks_path));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&adapter).unwrap().permissions().mode();
        assert_eq!(mode & 0o111, 0o111, "adapter must be executable");
    }
    let hooks_doc: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    let pre = hooks_doc["boss"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 1, "{pre:#?}");
    assert_eq!(pre[0]["matcher"], "*");
    let command = pre[0]["hooks"][0]["command"].as_str().unwrap();
    assert!(command.contains(&adapter.display().to_string()), "{command}");
    assert!(command.contains("BOSS_AGY_POLICY="), "{command}");
    assert_eq!(
        pre[0]["hooks"][0]["timeout"].as_u64(),
        Some(AUTHORIZATION_HOOK_TIMEOUT_SEC)
    );
    assert!(
        hooks_doc["boss"].get("SessionStart").is_some(),
        "SessionStart must forward progress: {hooks_doc:#}"
    );
    let policy_doc: Value = serde_json::from_str(&fs::read_to_string(&policy).unwrap()).unwrap();
    assert_eq!(policy_doc["approval"], "auto_approve");
    assert_eq!(policy_doc["worker_kind"], "standard");
    assert!(policy_doc.get("exported_paths").is_none());
    assert!(policy_doc["artifact_write_paths"].as_array().unwrap().is_empty());
    verify_attestation(&fx.process_home).unwrap();
}

#[test]
fn install_replaces_provisioned_hooks_with_the_boss_group() {
    let fx = Fixture::new("run-merge-1");
    let hooks_path = hooks_file_path(&fx.process_home);
    fs::write(
        &hooks_path,
        r#"{
  "hooks": {
    "SessionStart": [{"matcher": "*", "hooks": [{"type": "command", "command": "true"}]}],
    "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "/tmp/boss-event"}]}],
    "Stop": [{"matcher": "*", "hooks": [{"type": "command", "command": "/tmp/boss-event"}]}]
  }
}
"#,
    )
    .unwrap();
    fx.install(WorkerKind::Standard);
    let hooks_doc: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(hooks_doc["boss"].get("SessionStart").is_some());
    assert!(
        hooks_doc["boss"]["PostToolUse"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(hooks_doc["boss"]["Stop"].as_array().is_some_and(|a| !a.is_empty()));
    assert_eq!(hooks_doc["boss"]["PreToolUse"].as_array().unwrap().len(), 1);
}

#[test]
fn install_takes_over_pre_tool_use_inside_an_existing_boss_group() {
    let fx = Fixture::new("run-merge-boss");
    let hooks_path = hooks_file_path(&fx.process_home);
    fs::write(
        &hooks_path,
        r#"{
  "boss": {
    "SessionStart": [{"type": "command", "command": "/tmp/boss-event", "timeout": 15}],
    "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "/tmp/boss-event"}]}],
    "PostToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "/tmp/boss-event"}]}],
    "Stop": [{"type": "command", "command": "/tmp/boss-event", "timeout": 15}]
  }
}
"#,
    )
    .unwrap();
    fx.install(WorkerKind::Standard);
    let hooks_doc: Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
    assert!(hooks_doc.get("hooks").is_none());
    assert_eq!(hooks_doc["boss"].as_object().unwrap().len(), 6);
    assert!(
        hooks_doc["boss"]["SessionStart"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(
        hooks_doc["boss"]["PostToolUse"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
    );
    assert!(hooks_doc["boss"]["Stop"].as_array().is_some_and(|a| !a.is_empty()));
    let command = hooks_doc["boss"]["PreToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(command.contains("boss-agy-hook-adapter.py"), "{command}");
    assert!(command.contains("BOSS_AGY_POLICY="), "{command}");
}

#[test]
fn checkleft_raises_the_outer_hook_timeout() {
    let fx = Fixture::new("run-timeout-1");
    let checkleft = fx.tmp.path().join("boss-checkleft-push-guard.py");
    write_exec(&checkleft, approve_guard());
    fx.install_with(WorkerKind::Standard, |c| {
        c.checkleft_guard_script = Some(checkleft);
    });
    let hooks_doc: Value =
        serde_json::from_str(&fs::read_to_string(hooks_file_path(&fx.process_home)).unwrap()).unwrap();
    assert_eq!(
        hooks_doc["boss"]["PreToolUse"][0]["hooks"][0]["timeout"].as_u64(),
        Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS)
    );
}

#[test]
fn probe_attests_positive_and_denied_sentinels_and_content_binding() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-probe-1");
    fx.install(WorkerKind::Standard);
    let report = probe_authorization(&fx.process_home).expect("probe");
    assert!(report.ok);
    assert_eq!(report.positive_decision, "auto_approve");
    assert_eq!(report.denied_decision, "deny");
    assert!(
        report
            .denied_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("sudo") || reason.contains("recursive")),
        "{:?}",
        report.denied_reason
    );
    let attestation = verify_attestation(&fx.process_home).unwrap();
    let names: Vec<_> = attestation.entries.iter().map(|e| e.name.as_str()).collect();
    for required in ["adapter", "hooks", "policy", "settings", "guard:path"] {
        assert!(names.contains(&required), "missing {required} in {names:?}");
    }
}

#[test]
fn mutated_attested_artifacts_fail_the_probe() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-probe-mutate");
    fx.install(WorkerKind::Standard);
    probe_authorization(&fx.process_home).unwrap();

    let mutate = |path: &Path| {
        let mut body = fs::read_to_string(path).unwrap();
        body.push('\n');
        fs::write(path, body).unwrap();
    };

    mutate(&adapter_path(&fx.process_home));
    let err = probe_authorization(&fx.process_home).unwrap_err();
    assert!(
        format!("{err:#}").contains("binding") || format!("{err:#}").contains("changed"),
        "{err:#}"
    );
}

#[test]
fn mutated_hooks_policy_settings_and_guard_fail_binding() {
    let fx = Fixture::new("run-bind-mutate");
    fx.install(WorkerKind::Standard);
    verify_attestation(&fx.process_home).unwrap();

    let original_hooks = fs::read_to_string(hooks_file_path(&fx.process_home)).unwrap();
    fs::write(hooks_file_path(&fx.process_home), format!("{original_hooks}\n")).unwrap();
    assert!(verify_attestation(&fx.process_home).is_err());
    fs::write(hooks_file_path(&fx.process_home), original_hooks).unwrap();
    verify_attestation(&fx.process_home).unwrap();

    let original_policy = fs::read_to_string(policy_path(&fx.process_home)).unwrap();
    fs::write(policy_path(&fx.process_home), format!("{original_policy}\n")).unwrap();
    assert!(verify_attestation(&fx.process_home).is_err());
    fs::write(policy_path(&fx.process_home), original_policy).unwrap();

    let settings = super::super::home::session_settings_path_for_run(&fx.run_id).unwrap();
    let original_settings = fs::read_to_string(&settings).unwrap();
    fs::write(&settings, format!("{original_settings}\n")).unwrap();
    assert!(verify_attestation(&fx.process_home).is_err());
    fs::write(&settings, original_settings).unwrap();

    let original_guard = fs::read_to_string(fx.path_guard()).unwrap();
    fs::write(fx.path_guard(), format!("{original_guard}\n")).unwrap();
    assert!(verify_attestation(&fx.process_home).is_err());
}

#[test]
fn camelcase_toolcall_payload_translates_to_auto_approve() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-translate-1");
    fx.install(WorkerKind::Standard);
    let (code, body, stderr) = authorize(&fx.process_home, &run_command_payload("echo ok"));
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "auto_approve", "{body} stderr={stderr}");
}

#[test]
fn write_file_is_not_fail_closed_by_bash_only_guards() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-write-1");
    fx.install_with(WorkerKind::Standard, |c| {
        c.path_guard_script = None;
        c.data_dir = None;
    });
    let payload = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": fx.workspace().join("hello.txt").display().to_string(), "Contents": "hi"},
        }
    });
    let (code, body, stderr) = authorize(&fx.process_home, &payload);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "auto_approve", "{body} stderr={stderr}");
}

#[test]
fn structural_denies_cover_bypass_mcp_stdin_sudo_and_unknown_tools() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-struct-1");
    fx.install(WorkerKind::Standard);
    let cases = [
        (
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "echo hi", "BypassSandbox": true}}}),
            "BypassSandbox",
        ),
        (
            json!({"toolCall": {"name": "call_mcp_tool", "args": {"ServerName": "browser", "ToolName": "click"}}}),
            "MCP",
        ),
        (json!({"toolCall": {"name": "mcp_github", "args": {}}}), "MCP"),
        (
            json!({"toolCall": {"name": "manage_task", "args": {"Action": "send_input", "Input": "rm -rf /"}}}),
            "send_input",
        ),
        (
            json!({"toolCall": {"name": "manage_task", "args": {"Action": "list"}}}),
            "manage_task",
        ),
        (
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "sudo echo hi"}}}),
            "sudo",
        ),
        (
            json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "rm -rf /tmp/x"}}}),
            "recursive",
        ),
        (
            json!({"toolCall": {"name": "browser_subagent", "args": {}}}),
            "browser_subagent",
        ),
        (json!({"toolCall": {"name": "mystery_tool", "args": {}}}), "unknown"),
    ];
    for (payload, needle) in cases {
        let (code, body, stderr) = authorize(&fx.process_home, &payload);
        assert_eq!(code, 0, "{needle} stderr={stderr}");
        assert_eq!(decision(&body), "deny", "{needle}: {body}");
        let reason = body["reason"].as_str().unwrap_or_default();
        assert!(
            reason.to_lowercase().contains(&needle.to_lowercase())
                || reason.contains("MCP")
                || reason.contains("stdin")
                || reason.contains("destructive")
                || reason.contains("structurally"),
            "{needle}: {reason}"
        );
    }
}

#[test]
fn protected_configuration_is_denied() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-protect-1");
    fx.install(WorkerKind::Standard);
    let gemini = fx.process_home.join(".gemini/config/hooks.json");
    let payload = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": gemini.display().to_string(), "Contents": "owned"},
        }
    });
    let (code, body, stderr) = authorize(&fx.process_home, &payload);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
    assert!(
        body["reason"].as_str().unwrap_or_default().contains("protected"),
        "{body}"
    );
}

#[test]
fn reviewer_native_and_shell_writes_are_denied() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-reviewer-1");
    fx.install_with(WorkerKind::Reviewer, |c| {
        c.is_standard_worker = false;
        c.is_reviewer = true;
    });
    let write = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": fx.workspace().join("x.rs").display().to_string(), "Contents": "x"},
        }
    });
    let (code, body, stderr) = authorize(&fx.process_home, &write);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
    let redirect = run_command_payload("echo hi > /tmp/out");
    let (code, body, stderr) = authorize(&fx.process_home, &redirect);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
    let touch = run_command_payload("touch /tmp/out");
    let (code, body, stderr) = authorize(&fx.process_home, &touch);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
}

#[test]
fn reviewer_may_write_the_engine_owned_review_result_artifact() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-reviewer-artifact");
    fx.install_with(WorkerKind::Reviewer, |c| {
        c.is_standard_worker = false;
        c.is_reviewer = true;
    });
    let policy: Value = serde_json::from_str(&fs::read_to_string(policy_path(&fx.process_home)).unwrap()).unwrap();
    let artifact = policy["artifact_write_paths"][0]
        .as_str()
        .expect("reviewer artifact path");
    assert!(Path::new(artifact).is_absolute(), "{artifact}");
    let write = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": artifact, "Contents": "{\"findings\":[]}"},
        }
    });
    let (code, body, stderr) = authorize(&fx.process_home, &write);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "auto_approve", "{body} stderr={stderr}");

    let sibling = Path::new(artifact).with_file_name("sibling.review-result.json");
    let sibling_write = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": sibling.display().to_string(), "Contents": "{}"},
        }
    });
    let (code, body, stderr) = authorize(&fx.process_home, &sibling_write);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
    assert!(
        body["reason"]
            .as_str()
            .unwrap_or_default()
            .contains("must not modify files"),
        "{body}"
    );

    let workspace_write = json!({
        "toolCall": {
            "name": "write_file",
            "args": {"Path": fx.workspace().join("lib.rs").display().to_string(), "Contents": "x"},
        }
    });
    let (code, body, stderr) = authorize(&fx.process_home, &workspace_write);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
}

#[test]
fn allowlist_kinds_return_deny_unless_prior_grant() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-allowlist-1");
    fx.install_with(WorkerKind::AnswerAgent, |c| {
        c.is_standard_worker = false;
    });
    let (code, body, stderr) = authorize(&fx.process_home, &run_command_payload("echo ok"));
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny_unless_prior_grant", "{body}");
}

#[test]
fn captured_claude_commands_use_the_existing_progression_policy() {
    let fx = Fixture::with_workspace_kind("run-claude-capture", ExecutionWorkspaceKind::Scratch);
    fx.install_with(WorkerKind::Progression, |c| c.is_standard_worker = false);
    for capture in [
        include_str!("testdata/claude_1.5.23/sonnet-hooks.jsonl"),
        include_str!("testdata/claude_1.5.23/opus-hooks.jsonl"),
    ] {
        let payloads: Vec<Value> = capture
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let calls: Vec<_> = payloads
            .iter()
            .filter(|row| row["hookEventName"] == "PreToolUse")
            .collect();
        assert_eq!(calls.len(), 3);
        for (payload, expected) in calls
            .into_iter()
            .zip(["auto_approve", "auto_approve", "deny_unless_prior_grant"])
        {
            let (code, body, stderr) = authorize(&fx.process_home, payload);
            assert_eq!(code, 0, "{stderr}");
            assert_eq!(decision(&body), expected, "{body}");
        }
    }
}

#[test]
fn child_calls_share_the_same_authorization_entry() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-child-1");
    fx.install(WorkerKind::Standard);
    let invoke = json!({"toolCall": {"name": "invoke_subagent", "args": {"prompt": "hello"}}});
    let (code, body, stderr) = authorize(&fx.process_home, &invoke);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "auto_approve", "{body}");
    let denied_child = json!({
        "conversationId": "child-1",
        "toolCall": {"name": "run_command", "args": {"CommandLine": "sudo echo hi"}},
    });
    let (code, body, stderr) = authorize(&fx.process_home, &denied_child);
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
}

#[test]
fn measured_parent_child_subagent_flow_is_approved() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-subagent-flow");
    fx.install(WorkerKind::Standard);
    for payload in [
        json!({"toolCall": {"name": "define_subagent", "args": {"name": "helper", "prompt": "work"}}}),
        json!({"toolCall": {"name": "invoke_subagent", "args": {"prompt": "hello"}}}),
        json!({
            "conversationId": "child-1",
            "toolCall": {"name": "run_command", "args": {"CommandLine": "echo ok"}},
        }),
        json!({
            "conversationId": "child-1",
            "toolCall": {"name": "send_message", "args": {"text": "done"}},
        }),
    ] {
        let (code, body, stderr) = authorize(&fx.process_home, &payload);
        assert_eq!(code, 0, "{payload} stderr={stderr}");
        assert_eq!(decision(&body), "auto_approve", "{payload}: {body} {stderr}");
    }
}

#[test]
fn silent_forward_discards_forwarder_stdout() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-forward-1");
    write_exec(
        &fx.forwarder(),
        "#!/bin/sh\necho '{\"decision\":\"allow\"}'\ncat >/dev/null\n",
    );
    fx.install(WorkerKind::Standard);
    let (code, body, stderr) = authorize(&fx.process_home, &run_command_payload("echo ok"));
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(
        decision(&body),
        "auto_approve",
        "forwarder stdout must not authorize: {body}"
    );
}

#[test]
fn forwarder_failure_denies() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-forward-fail");
    write_exec(&fx.forwarder(), "#!/bin/sh\nexit 1\n");
    fx.install(WorkerKind::Standard);
    let (code, body, stderr) = authorize(&fx.process_home, &run_command_payload("echo ok"));
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
    assert!(
        body["reason"].as_str().unwrap_or_default().contains("forwarder"),
        "{body}"
    );
}

#[test]
fn pr_redirect_guard_denies_gh_pr_create_through_the_adapter() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-pr-1");
    fx.install(WorkerKind::Standard);
    let (code, body, stderr) = authorize(
        &fx.process_home,
        &run_command_payload("gh pr create --title x --body y"),
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
    let reason = body["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("CUBE_BIN") || reason.contains("pr create") || reason.contains("gh"),
        "{reason}"
    );
}

#[test]
fn git_store_guard_refuses_store_writes_via_agy_payload() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let layout = crate::git_store_guard::tests::cube_layout();
    let fx = Fixture::new("run-git-store-1");
    fx.install_with(WorkerKind::Standard, |c| {
        c.git_store_guard_script = Some(layout.script.clone());
        c.workspace_path = Some(layout.workspace.clone());
    });
    let store = layout.store.display();
    let (code, body, stderr) = authorize(
        &fx.process_home,
        &run_command_payload(&format!("git -C {store} fetch --depth=200 origin main")),
    );
    assert_eq!(code, 0, "stderr={stderr}");
    assert_eq!(decision(&body), "deny", "{body}");
}

#[test]
fn scratch_root_env_is_prefixed_onto_the_path_guard_command() {
    let fx = Fixture::new("run-scratch-prefix");
    let policy = expected_authorization_policy(
        &fx.process_home,
        WorkerKind::Standard,
        &fx.obs(),
        &fx.interception(|_| {}),
    )
    .unwrap();
    let guards = policy["guards"].as_array().expect("guards");
    let mut path_cmds = Vec::new();
    for guard in guards {
        let command = guard["command"].as_str().unwrap();
        if command.contains("BOSS_DATA_DIR=") {
            path_cmds.push(command);
            assert!(
                command.contains("BOSS_AGY_SCRATCH_ROOT="),
                "path guard must carry the scratch root: {command}"
            );
            assert!(
                command.find("BOSS_AGY_SCRATCH_ROOT=").unwrap() < command.find("BOSS_DATA_DIR=").unwrap(),
                "{command}"
            );
        } else {
            assert!(
                !command.contains("BOSS_AGY_SCRATCH_ROOT="),
                "scratch root must not land on a non-path guard: {command}"
            );
        }
    }
    assert_eq!(path_cmds.len(), 1, "{guards:?}");
}

#[test]
fn guard_commands_always_includes_boss_launch_guard() {
    let config = ToolUseInterceptionConfig {
        feature_flags_path: None,
        data_dir: None,
        path_guard_script: None,
        checkleft_guard_script: None,
        git_store_guard_script: None,
        is_revision: false,
        is_standard_worker: false,
        is_reviewer: false,
        is_review_guide: false,
        disable_ci_polling_guard: false,
        run_id: Some("run-1".into()),
        workspace_path: Some(PathBuf::from("/tmp/ws")),
    };
    let guards = crate::hook_guards::guard_commands(&config);
    assert_eq!(guards.len(), 2, "{config:?}");
    assert_eq!(guards[0].command, crate::claude::BOSS_LAUNCH_GUARD_COMMAND);
    assert_eq!(guards[0].matcher, "Bash");
    assert!(
        guards[1].command.contains(crate::github_repo_admin_guard::GUARD_MARKER),
        "{}",
        guards[1].command
    );
    assert_eq!(guards[1].matcher, "Bash");
}

#[test]
fn github_repo_admin_guard_refuses_writes_and_honors_kill_switch() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-gh-admin-1");
    fx.install(WorkerKind::Standard);

    // Mutating GitHub repo admin command is refused with the owner message.
    let (code, body, _) = authorize(
        &fx.process_home,
        &run_command_payload("gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true"),
    );
    assert_eq!(code, 0);
    assert_eq!(decision(&body), "deny", "{body}");
    assert!(body["reason"].as_str().unwrap_or("").contains("repo owner"), "{body}");

    // Read-only GET stays allowed.
    let (code, body, _) = authorize(
        &fx.process_home,
        &run_command_payload("gh api repos/spinyfin/mono/branches/main/protection"),
    );
    assert_eq!(code, 0);
    assert_eq!(decision(&body), "auto_approve", "{body}");

    // Flipping the kill switch off in feature-flags.toml allows the command at runtime.
    let boss_data_dir = fx.tmp.path().join("boss-data");
    std::fs::create_dir_all(&boss_data_dir).unwrap();
    std::fs::write(
        boss_data_dir.join("feature-flags.toml"),
        "github_repo_admin_guard = false\n",
    )
    .unwrap();
    let (code, body, _) = authorize(
        &fx.process_home,
        &run_command_payload("gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true"),
    );
    assert_eq!(code, 0);
    assert_eq!(decision(&body), "auto_approve", "{body}");
}

#[test]
fn never_emits_allow_ask_or_force_ask() {
    assert!(
        super::python3_available(),
        "python3 is required for adapter acceptance tests"
    );
    let fx = Fixture::new("run-vocab-1");
    fx.install(WorkerKind::Standard);
    let (code, body, _) = authorize(&fx.process_home, &run_command_payload("echo ok"));
    assert_eq!(code, 0);
    let decision = decision(&body);
    assert!(
        matches!(decision, "auto_approve" | "deny" | "deny_unless_prior_grant"),
        "{decision}"
    );
    assert_ne!(decision, "allow");
    assert_ne!(decision, "ask");
    assert_ne!(decision, "force_ask");
}

#[path = "adapter_failure_tests.rs"]
mod failure_tests;

#[path = "authorization_edge_tests.rs"]
mod edge_tests;

#[path = "review_regression_tests.rs"]
mod review_regression_tests;

#[path = "startup_tests.rs"]
mod startup_tests;

#[path = "protected_operand_tests.rs"]
mod protected_operand_tests;

#[path = "scratch_and_quoting_tests.rs"]
mod scratch_and_quoting_tests;

#[path = "scratch_workspace_tests.rs"]
mod scratch_workspace_tests;

#[path = "python_scratch_tests.rs"]
mod python_scratch_tests;

#[path = "command_grant_tests.rs"]
mod command_grant_tests;
