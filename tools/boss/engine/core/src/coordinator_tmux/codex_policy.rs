//! Qualified Codex coordinator permission profile.
//!
//! Renders the isolated `CODEX_HOME/config.toml`, `CODEX_HOME/rules/coordinator.rules`,
//! launch environment, and `spawn_agent` PreToolUse guard that qualification
//! established: `approval_policy = "on-request"`, `sandbox_mode = "read-only"`,
//! and `INITIAL_AGENT_MODE=read-only`. Production selection is not wired here;
//! a later runtime consumes these artifacts.
//!
//! `codex-cli` 0.177.3 rejects `approval_policy = "untrusted"`. `codex-acp`
//! 2.14.1 falls back to its own Auto mode unless `INITIAL_AGENT_MODE` is set
//! explicitly. The spawn_agent guard is defense in depth for
//! `fork_turns: "none"` (Codex defaults to forking).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use boss_engine_codex_hook_trust::{
    ArmRequest, CommandHookSpec, HookEvent, HookTrustAttestation, TrustObserver, arm_and_attest_with_observer,
    command_hook_trusted_hash, hook_state_key, resolve_absolute, write_attestation_file,
};
use boss_engine_driver::codex::{
    HOOK_TRUST_ATTESTATION_FILENAME, MaterializedGuard, append_hooks_toml, toml_basic_string, write_executable,
};
use boss_engine_driver::scoped_home::trust_path_variants;
use serde::Deserialize;
use serde_json::Value;

/// Filename of the spawn_agent PreToolUse guard under `$CODEX_HOME/guards/`.
pub const SPAWN_AGENT_GUARD_NAME: &str = "spawn_agent_fork_turns.py";

/// Filename of the execpolicy rules file under `$CODEX_HOME/rules/`.
pub const EXECPOLICY_RULES_NAME: &str = "coordinator.rules";

/// Launch environment that keeps `codex-acp` out of its Auto default.
pub const INITIAL_AGENT_MODE_ENV: &str = "INITIAL_AGENT_MODE";
pub const INITIAL_AGENT_MODE_VALUE: &str = "read-only";

/// Qualified coordinator approval policy. Never `"untrusted"`.
pub const APPROVAL_POLICY: &str = "on-request";

/// Qualified coordinator sandbox. Read-only so unapproved writes stay blocked.
pub const SANDBOX_MODE: &str = "read-only";

const COORDINATOR_PERMISSIONS_JSON: &str = include_str!("coordinator_permissions.json");

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ShellAllowRule {
    pub tokens: Vec<String>,
    pub claude_rule: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct ShellPromptRule {
    pub tokens: Vec<String>,
    pub justification: String,
}

/// Canonical coordinator command-preclearance policy and Codex doc-budget config,
/// shared with `CoordinatorPermissionsPolicy.swift` in the macOS app.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct CoordinatorPermissionsPolicy {
    pub codex_project_doc_max_bytes: usize,
    pub shell_allow: Vec<ShellAllowRule>,
    pub shell_prompt: Vec<ShellPromptRule>,
    pub claude_tools_allow: Vec<String>,
}

/// Return the parsed canonical coordinator permissions policy.
pub fn coordinator_permissions_policy() -> &'static CoordinatorPermissionsPolicy {
    static POLICY: OnceLock<CoordinatorPermissionsPolicy> = OnceLock::new();
    POLICY.get_or_init(|| {
        serde_json::from_str(COORDINATOR_PERMISSIONS_JSON)
            .expect("embedded coordinator_permissions.json must be valid JSON")
    })
}

/// Configured `project_doc_max_bytes` budget for coordinator `AGENTS.md`.
pub fn project_doc_max_bytes() -> usize {
    coordinator_permissions_policy().codex_project_doc_max_bytes
}

const SPAWN_AGENT_GUARD_SCRIPT: &str = r#"#!/usr/bin/env python3
"""Coordinator spawn_agent PreToolUse guard.

Fail closed unless fork_turns is exactly "none". Codex defaults to forking,
which shares the parent session's history including private handoff
credentials. Silence and exit 0 is approval: Codex has no allow token, and a
rejected JSON allow would fail open.
"""
import json
import sys

DENY_REASON = (
    'Coordinator spawn_agent must pass fork_turns: "none". '
    "Codex defaults to forking, which shares this session's history "
    "including private handoff credentials. Do not omit fork_turns and "
    'do not pass "all".'
)

MALFORMED = (
    "Blocked (fail-closed): spawn_agent guard could not parse this "
    "PreToolUse payload, so it cannot tell whether fork_turns is none."
)


def deny(reason):
    json.dump({"decision": "block", "reason": reason}, sys.stdout)
    sys.stdout.write("\n")
    raise SystemExit(0)


def main():
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw) if raw.strip() else None
    except json.JSONDecodeError:
        deny(MALFORMED)
    if not isinstance(payload, dict):
        deny(MALFORMED)
    tool = payload.get("tool_name") or payload.get("toolName")
    if tool != "spawn_agent":
        deny(MALFORMED)
    tool_input = payload.get("tool_input")
    if tool_input is None:
        tool_input = payload.get("toolInput")
    if tool_input is None:
        tool_input = {}
    if not isinstance(tool_input, dict):
        deny(DENY_REASON)
    fork = tool_input.get("fork_turns")
    if fork != "none":
        deny(DENY_REASON)
    raise SystemExit(0)


if __name__ == "__main__":
    main()
"#;

/// Rendered coordinator Codex policy: config body, execpolicy rules, launch env,
/// and relative paths once materialised under `CODEX_HOME`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoordinatorCodexPolicy {
    pub config_toml: String,
    pub execpolicy_rules: String,
    pub launch_env: Vec<(String, String)>,
    pub spawn_agent_guard_relpath: PathBuf,
    pub execpolicy_rules_relpath: PathBuf,
}

/// Launch env for a Codex coordinator session. Always sets
/// `INITIAL_AGENT_MODE=read-only`; never Auto.
pub fn coordinator_codex_launch_env() -> Vec<(String, String)> {
    vec![(INITIAL_AGENT_MODE_ENV.to_owned(), INITIAL_AGENT_MODE_VALUE.to_owned())]
}

/// Render `$CODEX_HOME/rules/coordinator.rules` from the shared
/// `coordinator_permissions.json` policy.
///
/// Emits `prefix_rule(..., decision="allow")` for every pre-cleared command
/// prefix and `prefix_rule(..., decision="prompt", justification=...)` for
/// destructive subcommands (such as `boss project delete`) that fall under a
/// broader allow prefix — Codex has no separate auto-mode classifier gate, and
/// execpolicy resolves overlapping rules in favour of the strictest decision.
pub fn render_coordinator_codex_execpolicy() -> String {
    let policy = coordinator_permissions_policy();
    let mut out = String::from(
        "# Boss-owned coordinator Codex execpolicy rules. Regenerated for the isolated home.\n\
         # Source of truth: tools/boss/engine/core/src/coordinator_tmux/coordinator_permissions.json\n\n",
    );
    for rule in &policy.shell_allow {
        let pattern = format_starlark_string_list(&rule.tokens);
        out.push_str(&format!("prefix_rule(pattern={pattern}, decision=\"allow\")\n"));
    }
    if !policy.shell_prompt.is_empty() {
        out.push('\n');
        for rule in &policy.shell_prompt {
            let pattern = format_starlark_string_list(&rule.tokens);
            let justification = toml_basic_string(&rule.justification);
            out.push_str(&format!(
                "prefix_rule(pattern={pattern}, decision=\"prompt\", justification={justification})\n"
            ));
        }
    }
    out
}

fn format_starlark_string_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|token| toml_basic_string(token)).collect();
    format!("[{}]", quoted.join(", "))
}

/// Render the isolated coordinator `config.toml` for `workspace`.
///
/// `guard_command` is the absolute path Codex will execute for the
/// spawn_agent PreToolUse hook. Callers materialise the script first.
pub fn render_coordinator_codex_config(workspace: &Path, guard_command: &Path) -> String {
    let trust_keys: Vec<String> = trust_path_variants(workspace)
        .iter()
        .map(|key| toml_basic_string(key))
        .collect();
    let migration_notice_projects: String = trust_keys.iter().map(|key| format!("{key} = true\n")).collect();
    let trusted_projects: String = trust_keys
        .iter()
        .map(|key| format!("[projects.{key}]\ntrust_level = \"trusted\"\n\n"))
        .collect();
    let max_bytes = project_doc_max_bytes();
    let base = format!(
        "# Boss-owned coordinator Codex config. Regenerated for the isolated home.\n\
         \n\
         cli_auth_credentials_store = \"file\"\n\
         approval_policy = \"{APPROVAL_POLICY}\"\n\
         sandbox_mode = \"{SANDBOX_MODE}\"\n\
         allow_login_shell = false\n\
         project_doc_max_bytes = {max_bytes}\n\
         \n\
         [notice.external_config_migration_prompts]\n\
         home = true\n\
         \n\
         [notice.external_config_migration_prompts.projects]\n\
         {migration_notice_projects}\n\
         [features]\n\
         external_agent_memory_import = false\n\
         shell_snapshot = false\n\
         \n\
         [shell_environment_policy]\n\
         inherit = \"all\"\n\
         experimental_use_profile = false\n\
         \n\
         {trusted_projects}"
    );
    let guards = [MaterializedGuard {
        command_path: guard_command.to_path_buf(),
        matcher: Some("spawn_agent"),
        timeout_sec: None,
    }];
    append_hooks_toml(&base, &guards)
}

/// Policy bundle for `workspace` before any files are written.
pub fn coordinator_codex_policy(workspace: &Path, guard_command: &Path) -> CoordinatorCodexPolicy {
    CoordinatorCodexPolicy {
        config_toml: render_coordinator_codex_config(workspace, guard_command),
        execpolicy_rules: render_coordinator_codex_execpolicy(),
        launch_env: coordinator_codex_launch_env(),
        spawn_agent_guard_relpath: PathBuf::from("guards").join(SPAWN_AGENT_GUARD_NAME),
        execpolicy_rules_relpath: PathBuf::from("rules").join(EXECPOLICY_RULES_NAME),
    }
}

/// Write the qualified coordinator Codex home: config, execpolicy rules,
/// spawn_agent guard, and hook-trust attestation. `observer` is injected so
/// unit tests can prove arming without a live Codex binary.
pub fn materialize_coordinator_codex_home<O: TrustObserver>(
    codex_home: &Path,
    workspace: &Path,
    observer: &O,
) -> Result<HookTrustAttestation> {
    let guards_dir = codex_home.join("guards");
    fs::create_dir_all(&guards_dir).with_context(|| format!("creating {}", guards_dir.display()))?;
    let guard_path = guards_dir.join(SPAWN_AGENT_GUARD_NAME);
    write_executable(&guard_path, SPAWN_AGENT_GUARD_SCRIPT)?;
    let guard_abs = resolve_absolute(&guard_path);

    let rules_dir = codex_home.join("rules");
    fs::create_dir_all(&rules_dir).with_context(|| format!("creating {}", rules_dir.display()))?;
    let rules_path = rules_dir.join(EXECPOLICY_RULES_NAME);
    fs::write(&rules_path, render_coordinator_codex_execpolicy())
        .with_context(|| format!("writing {}", rules_path.display()))?;

    let config_path = codex_home.join("config.toml");
    let config = render_coordinator_codex_config(workspace, &guard_abs);
    fs::write(&config_path, &config).with_context(|| format!("writing {}", config_path.display()))?;

    let config_abs = resolve_absolute(&config_path);
    let home_abs = resolve_absolute(codex_home);
    let cwd_abs = resolve_absolute(workspace);

    let hook = CommandHookSpec::builder()
        .event(HookEvent::PreToolUse)
        .matcher("spawn_agent")
        .command(guard_abs)
        .group_index(0usize)
        .handler_index(0usize)
        .require_guard_executable(true)
        .build();
    let request = ArmRequest::builder()
        .codex_home(home_abs)
        .config_path(config_abs)
        .cwd(cwd_abs)
        .hooks(vec![hook])
        .codex_bin(PathBuf::from("/usr/bin/false"))
        .build();
    let attestation = arm_and_attest_with_observer(&request, observer)
        .map_err(|err| anyhow!("Codex coordinator hook-trust gate refused spawn_agent guard: {err}"))?;
    let attestation_path = codex_home.join(HOOK_TRUST_ATTESTATION_FILENAME);
    write_attestation_file(&attestation_path, &attestation)
        .map_err(|err| anyhow!("writing coordinator hook-trust attestation: {err}"))?;
    Ok(attestation)
}

/// Run the materialised spawn_agent guard against one PreToolUse payload.
pub fn evaluate_spawn_agent_guard(guard_path: &Path, payload: &Value) -> Result<SpawnAgentGuardVerdict> {
    let mut child = Command::new("python3")
        .arg(guard_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("spawning python3 {}", guard_path.display()))?;
    let stdin = child
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow!("spawn_agent guard stdin missing"))?;
    stdin
        .write_all(payload.to_string().as_bytes())
        .context("writing spawn_agent guard payload")?;
    let output = child.wait_with_output().context("waiting for spawn_agent guard")?;
    if !output.status.success() {
        bail!(
            "spawn_agent guard exited {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Ok(SpawnAgentGuardVerdict::Allow);
    }
    let parsed: Value = serde_json::from_str(trimmed).with_context(|| format!("parsing guard stdout: {trimmed}"))?;
    match parsed.get("decision").and_then(Value::as_str) {
        Some("block") => {
            let reason = parsed.get("reason").and_then(Value::as_str).unwrap_or("").to_owned();
            if reason.trim().is_empty() {
                bail!("spawn_agent guard blocked without a reason: {trimmed}");
            }
            Ok(SpawnAgentGuardVerdict::Deny { reason })
        }
        _ => bail!("spawn_agent guard produced a non-block stdout Codex would fail open on: {trimmed}"),
    }
}

/// Guard stdout contract: silence is allow; `decision=block` with a reason denies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnAgentGuardVerdict {
    Allow,
    Deny { reason: String },
}

/// Trusted-hash the spawn_agent hook would stamp for `guard_command`.
pub fn spawn_agent_trusted_hash(config_path: &Path, guard_command: &Path) -> (String, String) {
    let command = resolve_absolute(guard_command);
    let config = resolve_absolute(config_path);
    let hash = command_hook_trusted_hash(
        HookEvent::PreToolUse,
        &command.to_string_lossy(),
        Some("spawn_agent"),
        HookEvent::PreToolUse.default_timeout_sec(),
        false,
    );
    let key = hook_state_key(&config, HookEvent::PreToolUse, 0, 0);
    (key, hash)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use boss_engine_codex_hook_trust::{ObservedHook, TrustGateError};
    use serde_json::json;

    use super::*;

    struct FakeObserver {
        responses: Mutex<BTreeMap<String, (String, String, bool)>>,
        fail: Mutex<Option<String>>,
    }

    impl FakeObserver {
        fn new() -> Self {
            Self {
                responses: Mutex::new(BTreeMap::new()),
                fail: Mutex::new(None),
            }
        }

        fn set(&self, key: &str, status: &str, hash: &str) {
            self.responses
                .lock()
                .unwrap()
                .insert(key.to_string(), (status.to_string(), hash.to_string(), true));
        }

        fn fail_with(&self, msg: &str) {
            *self.fail.lock().unwrap() = Some(msg.to_string());
        }
    }

    impl TrustObserver for FakeObserver {
        fn observe_hooks(&self, _codex_home: &Path, _cwd: &Path) -> Result<Vec<ObservedHook>, TrustGateError> {
            if let Some(msg) = self.fail.lock().unwrap().clone() {
                return Err(TrustGateError::ObservationFailed { detail: msg });
            }
            let map = self.responses.lock().unwrap();
            if map.is_empty() {
                return Err(TrustGateError::ObservationFailed {
                    detail: "fake observer has no entries — silence is not success".into(),
                });
            }
            Ok(map
                .iter()
                .map(|(key, (status, hash, enabled))| ObservedHook {
                    key: key.clone(),
                    trust_status: status.clone(),
                    current_hash: hash.clone(),
                    enabled: *enabled,
                })
                .collect())
        }
    }

    fn parse_config(body: &str) -> toml::Value {
        toml::from_str(body).unwrap_or_else(|err| panic!("coordinator config must be valid TOML: {err}\n{body}"))
    }

    fn test_codex_binary() -> PathBuf {
        let raw = std::env::var_os("BOSS_TEST_CODEX").expect("Bazel must provide pinned BOSS_TEST_CODEX");
        let path = PathBuf::from(raw);
        path.canonicalize().unwrap_or(path)
    }

    fn check_execpolicy(codex_bin: &Path, codex_home: &Path, rules_path: &Path, argv: &[&str]) -> Value {
        let output = Command::new(codex_bin)
            .env("CODEX_HOME", codex_home)
            .args(["execpolicy", "check", "--rules"])
            .arg(rules_path)
            .arg("--")
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("spawn codex execpolicy check");
        assert!(
            output.status.success(),
            "codex execpolicy check failed for {argv:?} (status {}):\nstderr: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        serde_json::from_str(stdout.trim())
            .unwrap_or_else(|err| panic!("parsing execpolicy check stdout for {argv:?}: {err}\n{stdout}"))
    }

    #[test]
    fn config_is_the_qualified_on_request_read_only_profile() {
        let workspace = Path::new("/tmp/boss-coord-session");
        let guard = Path::new("/tmp/home/guards/spawn_agent_fork_turns.py");
        let rendered = render_coordinator_codex_config(workspace, guard);
        let value = parse_config(&rendered);
        assert_eq!(value["approval_policy"].as_str(), Some(APPROVAL_POLICY));
        assert_eq!(value["sandbox_mode"].as_str(), Some(SANDBOX_MODE));
        assert_eq!(value["cli_auth_credentials_store"].as_str(), Some("file"));
        assert_eq!(value["allow_login_shell"].as_bool(), Some(false));
        assert_eq!(
            value["project_doc_max_bytes"].as_integer(),
            Some(project_doc_max_bytes() as i64)
        );
        assert!(
            project_doc_max_bytes() > 32 * 1024,
            "project_doc_max_bytes must exceed Codex's 32 KiB default"
        );
        assert_eq!(value["features"]["external_agent_memory_import"].as_bool(), Some(false));
        assert_eq!(value["features"]["shell_snapshot"].as_bool(), Some(false));
        assert_eq!(value["shell_environment_policy"]["inherit"].as_str(), Some("all"));
        assert_eq!(
            value["shell_environment_policy"]["experimental_use_profile"].as_bool(),
            Some(false)
        );
        assert!(!rendered.contains("untrusted"));
        assert!(!rendered.contains("approval_policy = \"never\""));
        assert!(!rendered.contains("Auto"));
        let projects = value["projects"].as_table().expect("projects table");
        assert!(!projects.is_empty());
        for project in projects.values() {
            assert_eq!(project["trust_level"].as_str(), Some("trusted"));
        }
        let hooks = value["hooks"]["PreToolUse"].as_array().expect("PreToolUse hooks");
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["matcher"].as_str(), Some("spawn_agent"));
        assert_eq!(hooks[0]["hooks"][0]["command"].as_str(), Some(guard.to_str().unwrap()));
    }

    #[test]
    fn launch_env_pins_read_only_and_never_auto() {
        let env = coordinator_codex_launch_env();
        assert_eq!(
            env,
            vec![(INITIAL_AGENT_MODE_ENV.to_owned(), INITIAL_AGENT_MODE_VALUE.to_owned())]
        );
        assert_eq!(INITIAL_AGENT_MODE_VALUE, "read-only");
        assert_ne!(INITIAL_AGENT_MODE_VALUE.to_ascii_lowercase(), "auto");
        assert_ne!(APPROVAL_POLICY, "untrusted");
    }

    #[test]
    fn emitted_execpolicy_preclears_allowed_commands_and_gates_destructive_or_unlisted() {
        let codex_bin = test_codex_binary();
        let tmp = tempfile::tempdir().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let rules_dir = codex_home.join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        let rules_path = rules_dir.join(EXECPOLICY_RULES_NAME);
        fs::write(&rules_path, render_coordinator_codex_execpolicy()).unwrap();

        for allowed in [
            &["boss", "task", "list", "--json"][..],
            &["boss", "task", "delete", "task-id"][..],
            &["boss", "handoff", "write", "--authorization", "tok", "-"][..],
            &["bossctl", "agents", "list"][..],
            &["gh", "pr", "view", "12", "--json", "title"][..],
            &["gh", "pr", "edit", "12", "--title", "new"][..],
            &["gh", "issue", "list"][..],
            &["jj", "status"][..],
            &["jj", "log", "-r", "@"][..],
            &["jj", "diff", "-r", "@"][..],
        ] {
            let verdict = check_execpolicy(&codex_bin, &codex_home, &rules_path, allowed);
            assert_eq!(
                verdict.get("decision").and_then(Value::as_str),
                Some("allow"),
                "expected allow for {allowed:?}, got {verdict}"
            );
        }

        // Destructive override: `boss project delete` falls under `boss` allow
        // but must require explicit approval because Codex has no separate
        // auto-mode classifier second gate.
        let project_delete = check_execpolicy(
            &codex_bin,
            &codex_home,
            &rules_path,
            &["boss", "project", "delete", "proj-1"],
        );
        assert_eq!(
            project_delete.get("decision").and_then(Value::as_str),
            Some("prompt"),
            "expected prompt override for boss project delete, got {project_delete}"
        );

        // Unlisted / mutating / compound-shell commands must not match any
        // allow rule so `approval_policy = "on-request"` prompts.
        let gh_merge_argv: Vec<&str> = "gh pr merge 12".split_whitespace().collect();
        for not_precleared in [
            &["git", "push", "origin", "main"][..],
            gh_merge_argv.as_slice(),
            &["jj", "git", "push"][..],
            &["rm", "-rf", "/tmp/something"][..],
            &["/bin/zsh", "-lc", "boss task list && git push origin main"][..],
        ] {
            let verdict = check_execpolicy(&codex_bin, &codex_home, &rules_path, not_precleared);
            assert_eq!(
                verdict.get("decision"),
                None,
                "expected no preclearance decision for {not_precleared:?}, got {verdict}"
            );
            assert_eq!(
                verdict.get("matchedRules").and_then(Value::as_array).map(Vec::len),
                Some(0),
                "expected zero matched rules for {not_precleared:?}, got {verdict}"
            );
        }
    }

    #[test]
    fn rendered_config_and_execpolicy_load_under_strict_config_on_pinned_codex() {
        let codex_bin = test_codex_binary();
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        let codex_home = tmp.path().join("codex-home");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(codex_home.join("guards")).unwrap();
        fs::create_dir_all(codex_home.join("rules")).unwrap();

        let guard_path = codex_home.join("guards").join(SPAWN_AGENT_GUARD_NAME);
        write_executable(&guard_path, SPAWN_AGENT_GUARD_SCRIPT).unwrap();
        let guard_abs = resolve_absolute(&guard_path);
        fs::write(
            codex_home.join("rules").join(EXECPOLICY_RULES_NAME),
            render_coordinator_codex_execpolicy(),
        )
        .unwrap();
        fs::write(
            codex_home.join("config.toml"),
            render_coordinator_codex_config(&workspace, &guard_abs),
        )
        .unwrap();

        let mut child = Command::new(&codex_bin)
            .current_dir(&workspace)
            .env("CODEX_HOME", &codex_home)
            .args([
                "exec",
                "--json",
                "--strict-config",
                "--skip-git-repo-check",
                "-c",
                "model_provider=boss_coord_probe",
                "-c",
                r#"model_providers.boss_coord_probe={name="probe",base_url="http://127.0.0.1:1/v1",wire_api="responses"}"#,
                "hi",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn codex exec");

        enum Line {
            Stdout(String),
            Stderr(String),
        }
        let (tx, rx) = std::sync::mpsc::channel::<Line>();
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let tx_out = tx.clone();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx_out.send(Line::Stdout(line)).is_err() {
                    break;
                }
            }
        });
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                if tx.send(Line::Stderr(line)).is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut saw_thread_started = false;
        let mut stderr_lines = Vec::new();
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match rx.recv_timeout(remaining) {
                Ok(Line::Stdout(line)) => {
                    if line.contains("\"thread.started\"") {
                        saw_thread_started = true;
                        break;
                    }
                }
                Ok(Line::Stderr(line)) => {
                    stderr_lines.push(line);
                }
                Err(_) => break,
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(
            saw_thread_started,
            "pinned codex did not reach thread.started under --strict-config; stderr:\n{}",
            stderr_lines.join("\n")
        );
    }

    #[test]
    fn spawn_agent_guard_allows_none_and_denies_everything_else() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = tmp.path().join(SPAWN_AGENT_GUARD_NAME);
        write_executable(&guard, SPAWN_AGENT_GUARD_SCRIPT).unwrap();

        let allow = evaluate_spawn_agent_guard(
            &guard,
            &json!({"tool_name": "spawn_agent", "tool_input": {"fork_turns": "none"}}),
        )
        .unwrap();
        assert_eq!(allow, SpawnAgentGuardVerdict::Allow);

        for payload in [
            json!({"tool_name": "spawn_agent", "tool_input": {"fork_turns": "all"}}),
            json!({"tool_name": "spawn_agent", "tool_input": {}}),
            json!({"tool_name": "spawn_agent"}),
            json!({"tool_name": "spawn_agent", "tool_input": {"forkTurns": "none"}}),
            json!("not-an-object"),
        ] {
            let verdict = evaluate_spawn_agent_guard(&guard, &payload).unwrap();
            match verdict {
                SpawnAgentGuardVerdict::Deny { reason } => {
                    assert!(!reason.trim().is_empty(), "block must carry a reason");
                }
                SpawnAgentGuardVerdict::Allow => panic!("expected deny for {payload}"),
            }
        }
    }

    #[test]
    fn materialize_attests_spawn_agent_hook_with_observer() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let workspace = tmp.path().join("session");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&workspace).unwrap();

        let guard_path = home.join("guards").join(SPAWN_AGENT_GUARD_NAME);
        fs::create_dir_all(guard_path.parent().unwrap()).unwrap();
        write_executable(&guard_path, SPAWN_AGENT_GUARD_SCRIPT).unwrap();
        let config_path = home.join("config.toml");
        fs::write(&config_path, "placeholder\n").unwrap();
        let (key, hash) = spawn_agent_trusted_hash(&config_path, &guard_path);
        let observer = FakeObserver::new();
        observer.set(&key, "trusted", &hash);

        let attestation = materialize_coordinator_codex_home(&home, &workspace, &observer).unwrap();
        assert_eq!(attestation.hooks.len(), 1);
        assert_eq!(attestation.hooks[0].matcher.as_deref(), Some("spawn_agent"));
        assert_eq!(attestation.hooks[0].observed_trust_status, "trusted");
        let config = fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(config.contains("approval_policy = \"on-request\""));
        assert!(config.contains("sandbox_mode = \"read-only\""));
        assert!(config.contains(&format!("project_doc_max_bytes = {}", project_doc_max_bytes())));
        assert!(config.contains("shell_snapshot = false"));
        assert!(config.contains("[shell_environment_policy]"));
        assert!(!config.contains("untrusted"));
        let rules = fs::read_to_string(home.join("rules").join(EXECPOLICY_RULES_NAME)).unwrap();
        assert_eq!(rules, render_coordinator_codex_execpolicy());
        assert!(home.join(HOOK_TRUST_ATTESTATION_FILENAME).is_file());
    }

    #[test]
    fn materialize_refuses_when_observer_is_silent() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let workspace = tmp.path().join("session");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let observer = FakeObserver::new();
        observer.fail_with("silence is not success");
        let err = materialize_coordinator_codex_home(&home, &workspace, &observer).unwrap_err();
        assert!(err.to_string().contains("silence is not success"));
    }
}
