//! Qualified Codex coordinator permission profile.
//!
//! Renders the isolated `CODEX_HOME/config.toml`, `CODEX_HOME/rules/coordinator.rules`,
//! launch environment, and coordinator PreToolUse guard that qualification
//! established: `approval_policy = "on-request"`, `sandbox_mode = "read-only"`,
//! and `INITIAL_AGENT_MODE=read-only`. Production selection is not wired here;
//! a later runtime consumes these artifacts.
//!
//! `codex-cli` 0.177.3 rejects `approval_policy = "untrusted"`. `codex-acp`
//! 2.14.1 falls back to its own Auto mode unless `INITIAL_AGENT_MODE` is set
//! explicitly. The spawn_agent guard is defense in depth for
//! `fork_turns: "none"` (Codex defaults to forking). Codex execpolicy
//! prefixes are enumerated per subcommand so a global flag before the
//! verb (`boss --json project delete`) is not precleared.

use std::fs;
#[cfg(test)]
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[cfg(test)]
use anyhow::bail;
use anyhow::{Context, Result, anyhow};
use boss_engine_codex_hook_trust::{
    ArmRequest, CommandHookSpec, HookEvent, HookTrustAttestation, TrustObserver, arm_and_attest_with_observer,
    resolve_absolute, write_attestation_file,
};
#[cfg(test)]
use boss_engine_codex_hook_trust::{command_hook_trusted_hash, hook_state_key};
use boss_engine_driver::codex::{
    HOOK_TRUST_ATTESTATION_FILENAME, MaterializedGuard, append_hooks_toml, materialize_fail_closed_guard,
    toml_basic_string,
};
use boss_engine_driver::scoped_home::trust_path_variants;
use serde::Deserialize;
#[cfg(test)]
use serde_json::Value;

/// Guard name passed to [`materialize_fail_closed_guard`]. The wrapper
/// Codex invokes is `$CODEX_HOME/guards/00_spawn_agent_fork_turns.sh`.
pub const SPAWN_AGENT_GUARD_NAME: &str = "spawn_agent_fork_turns";

/// Matcher for the coordinator policy guard. `.*` so a namespaced
/// Codex tool name (`collaborationspawn_agent`, `collaboration.spawn_agent`)
/// still reaches the script; the script itself decides which tools to inspect.
pub const SPAWN_AGENT_GUARD_MATCHER: &str = ".*";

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
    pub claude_rule: String,
    /// Codex execpolicy prefixes. Each inner list is one `prefix_rule`.
    /// Enumerated so a blanket `["boss"]` / `["bossctl"]` cannot preclear
    /// destructive verbs, and a global flag before the subcommand cannot
    /// ride a three-token prompt rule.
    pub codex_prefixes: Vec<Vec<String>>,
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
"""Coordinator PreToolUse guard (spawn_agent fork_turns + jj --config/--tool).

Speak Claude Code's hook dialect (approve / block). The fail-closed shim
translates that into Codex's deny-only vocabulary: approve becomes silence,
block becomes decision=block with a reason. Empty stdout is a shim error,
not approval.

Fail closed on spawn_agent unless fork_turns is exactly "none". Codex
defaults to forking, which shares the parent session's history including
private handoff credentials. Namespaced tool names
(collaborationspawn_agent, collaboration.spawn_agent) are treated as
spawn_agent.

Also deny jj log/diff/status invocations that pass --config or --tool,
which can launch an arbitrary program while the execpolicy prefix still
matches. Other tools are approved so matcher `.*` does not block the rest
of the session.
"""
import json
import shlex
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

JJ_DENY = (
    "Blocked: coordinator jj log/diff/status must not pass --config or "
    "--tool, which can launch an arbitrary program outside the read-only "
    "sandbox."
)


def deny(reason):
    json.dump({"decision": "block", "reason": reason}, sys.stdout)
    sys.stdout.write("\n")
    raise SystemExit(0)


def allow():
    json.dump({"decision": "approve"}, sys.stdout)
    sys.stdout.write("\n")
    raise SystemExit(0)


def spawn_tool_name(tool):
    if not isinstance(tool, str) or not tool:
        return False
    compact = tool.replace(".", "").replace("_", "").replace("-", "").lower()
    return compact.endswith("spawnagent") or compact == "agent"


def jj_argv(command):
    if not isinstance(command, str) or not command.strip():
        return None
    try:
        tokens = shlex.split(command)
    except ValueError:
        return None
    i = 0
    while i < len(tokens) and "=" in tokens[i] and not tokens[i].startswith("-"):
        i += 1
    tokens = tokens[i:]
    if len(tokens) < 2:
        return None
    if tokens[0] == "jj" and tokens[1] in ("log", "diff", "status"):
        return tokens
    return None


def has_jj_escape(tokens):
    for token in tokens[2:]:
        if token in ("--config", "--tool") or token.startswith("--config=") or token.startswith("--tool="):
            return True
    return False


def main():
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw) if raw.strip() else None
    except json.JSONDecodeError:
        deny(MALFORMED)
    if not isinstance(payload, dict):
        deny(MALFORMED)
    tool = payload.get("tool_name") or payload.get("toolName")
    tool_input = payload.get("tool_input")
    if tool_input is None:
        tool_input = payload.get("toolInput")
    if tool_input is None:
        tool_input = {}

    if spawn_tool_name(tool):
        if not isinstance(tool_input, dict):
            deny(DENY_REASON)
        fork = tool_input.get("fork_turns")
        if fork != "none":
            deny(DENY_REASON)
        allow()

    command = None
    if isinstance(tool_input, dict):
        command = tool_input.get("command")
    arguments = payload.get("arguments")
    if command is None and isinstance(arguments, dict):
        command = arguments.get("command")
    tokens = jj_argv(command) if command is not None else None
    if tokens is not None and has_jj_escape(tokens):
        deny(JJ_DENY)
    allow()


if __name__ == "__main__":
    main()
"#;

/// Launch env for a Codex coordinator session. Always sets
/// `INITIAL_AGENT_MODE=read-only`; never Auto.
pub fn coordinator_codex_launch_env() -> Vec<(String, String)> {
    vec![(INITIAL_AGENT_MODE_ENV.to_owned(), INITIAL_AGENT_MODE_VALUE.to_owned())]
}

/// Render `$CODEX_HOME/rules/coordinator.rules` from the shared
/// `coordinator_permissions.json` policy.
///
/// Emits `prefix_rule(..., decision="allow")` for every enumerated Codex
/// prefix and `prefix_rule(..., decision="prompt", justification=...)` for
/// destructive subcommands (such as `boss project delete`). Codex has no
/// separate auto-mode classifier gate. Prefixes start at argv[0], so a
/// global flag before the subcommand (`boss --json project delete`) does
/// not match a verb prefix and is not precleared.
pub fn render_coordinator_codex_execpolicy() -> String {
    let policy = coordinator_permissions_policy();
    let mut out = String::from(
        "# Boss-owned coordinator Codex execpolicy rules. Regenerated for the isolated home.\n\
         # Source of truth: tools/boss/engine/core/src/coordinator_tmux/coordinator_permissions.json\n\n",
    );
    for rule in &policy.shell_allow {
        for prefix in &rule.codex_prefixes {
            let pattern = format_starlark_string_list(prefix);
            out.push_str(&format!("prefix_rule(pattern={pattern}, decision=\"allow\")\n"));
        }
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
        matcher: Some(SPAWN_AGENT_GUARD_MATCHER),
        timeout_sec: None,
    }];
    append_hooks_toml(&base, &guards)
}

/// Write the qualified coordinator Codex home: config, execpolicy rules,
/// spawn_agent guard (fail-closed wrapper), and hook-trust attestation.
/// `observer` is injected so unit tests can prove arming without a live
/// Codex binary.
pub fn materialize_coordinator_codex_home<O: TrustObserver>(
    codex_home: &Path,
    workspace: &Path,
    observer: &O,
) -> Result<HookTrustAttestation> {
    let materialized = materialize_fail_closed_guard(
        codex_home,
        SPAWN_AGENT_GUARD_NAME,
        SPAWN_AGENT_GUARD_SCRIPT,
        SPAWN_AGENT_GUARD_MATCHER,
    )
    .context("materialising coordinator spawn_agent fail-closed guard")?;
    let guard_abs = resolve_absolute(&materialized.command_path);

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
        .matcher(SPAWN_AGENT_GUARD_MATCHER)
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

/// Run the materialised fail-closed wrapper against one PreToolUse payload.
/// Codex-dialect stdout: silence is allow; `decision=block` with a reason denies.
#[cfg(test)]
fn evaluate_spawn_agent_guard(guard_path: &Path, payload: &Value) -> Result<SpawnAgentGuardVerdict> {
    evaluate_spawn_agent_guard_with_path(guard_path, payload, None)
}

#[cfg(test)]
fn evaluate_spawn_agent_guard_with_path(
    guard_path: &Path,
    payload: &Value,
    path: Option<&std::ffi::OsStr>,
) -> Result<SpawnAgentGuardVerdict> {
    let mut command = Command::new(guard_path);
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(path) = path {
        command.env("PATH", path);
    }
    let mut child = command
        .spawn()
        .with_context(|| format!("spawning coordinator guard wrapper {}", guard_path.display()))?;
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

/// Guard stdout contract after the fail-closed wrapper: silence is allow;
/// `decision=block` with a reason denies.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
enum SpawnAgentGuardVerdict {
    Allow,
    Deny { reason: String },
}

/// Trusted-hash the spawn_agent hook would stamp for `guard_command`.
#[cfg(test)]
fn spawn_agent_trusted_hash(config_path: &Path, guard_command: &Path) -> (String, String) {
    let command = resolve_absolute(guard_command);
    let config = resolve_absolute(config_path);
    let hash = command_hook_trusted_hash(
        HookEvent::PreToolUse,
        &command.to_string_lossy(),
        Some(SPAWN_AGENT_GUARD_MATCHER),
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

    fn assert_not_precleared(codex_bin: &Path, codex_home: &Path, rules_path: &Path, argv: &[&str]) {
        let verdict = check_execpolicy(codex_bin, codex_home, rules_path, argv);
        assert_eq!(
            verdict.get("decision"),
            None,
            "expected no preclearance decision for {argv:?}, got {verdict}"
        );
        assert_eq!(
            verdict.get("matchedRules").and_then(Value::as_array).map(Vec::len),
            Some(0),
            "expected zero matched rules for {argv:?}, got {verdict}"
        );
    }

    fn materialize_guard_wrapper(codex_home: &Path) -> PathBuf {
        materialize_fail_closed_guard(
            codex_home,
            SPAWN_AGENT_GUARD_NAME,
            SPAWN_AGENT_GUARD_SCRIPT,
            SPAWN_AGENT_GUARD_MATCHER,
        )
        .unwrap()
        .command_path
    }

    fn fixture_payload(body: &str) -> Value {
        serde_json::from_str(body).expect("pinned Codex PreToolUse fixture must be valid JSON")
    }

    #[test]
    fn config_is_the_qualified_on_request_read_only_profile() {
        let workspace = Path::new("/tmp/boss-coord-session");
        let guard = Path::new("/tmp/home/guards/00_spawn_agent_fork_turns.sh");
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
        assert_eq!(hooks[0]["matcher"].as_str(), Some(SPAWN_AGENT_GUARD_MATCHER));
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
            &["boss", "project", "list"][..],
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

        // Exact argv still matches the prompt rule. Flag-first forms do not:
        // execpolicy prefixes start at argv[0], and no enumerated allow covers
        // `boss --json …`.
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

        let gh_merge_argv: Vec<&str> = "gh pr merge 12".split_whitespace().collect();
        for not_precleared in [
            &["boss", "--json", "project", "delete", "proj-1"][..],
            &["boss", "--quiet", "--no-input", "project", "delete", "proj-1"][..],
            &["boss", "uninstall", "--purge-state", "--yes"][..],
            &["boss", "release"][..],
            &["boss", "shake"][..],
            &["boss", "engine", "stop"][..],
            &["bossctl", "flags", "set"][..],
            &["git", "push", "origin", "main"][..],
            gh_merge_argv.as_slice(),
            &["jj", "git", "push"][..],
            &["rm", "-rf", "/tmp/something"][..],
            &["/bin/zsh", "-lc", "boss task list && git push origin main"][..],
        ] {
            assert_not_precleared(&codex_bin, &codex_home, &rules_path, not_precleared);
        }

        let rules = render_coordinator_codex_execpolicy();
        assert!(
            !rules.contains("prefix_rule(pattern=[\"boss\"],"),
            "blanket [\"boss\"] allow must not be emitted:\n{rules}"
        );
        assert!(
            !rules.contains("prefix_rule(pattern=[\"bossctl\"],"),
            "blanket [\"bossctl\"] allow must not be emitted:\n{rules}"
        );
        for rule in &coordinator_permissions_policy().shell_allow {
            assert!(
                !rule.codex_prefixes.is_empty(),
                "Claude rule {} has no Codex prefixes",
                rule.claude_rule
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

        let guard_abs = materialize_guard_wrapper(&codex_home);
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
        let guard = materialize_guard_wrapper(tmp.path());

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
    fn spawn_agent_guard_uses_pinned_codex_pretooluse_fixtures() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path());

        let none = fixture_payload(include_str!("fixtures/codex_spawn_agent_pretooluse_none.json"));
        assert_eq!(
            evaluate_spawn_agent_guard(&guard, &none).unwrap(),
            SpawnAgentGuardVerdict::Allow
        );

        let all = fixture_payload(include_str!("fixtures/codex_spawn_agent_pretooluse_all.json"));
        match evaluate_spawn_agent_guard(&guard, &all).unwrap() {
            SpawnAgentGuardVerdict::Deny { reason } => {
                assert!(reason.contains("fork_turns"), "{reason}");
            }
            SpawnAgentGuardVerdict::Allow => panic!("expected deny for fork_turns=all fixture"),
        }

        let namespaced_none = fixture_payload(include_str!(
            "fixtures/codex_collaborationspawn_agent_pretooluse_none.json"
        ));
        assert_eq!(
            evaluate_spawn_agent_guard(&guard, &namespaced_none).unwrap(),
            SpawnAgentGuardVerdict::Allow
        );

        let namespaced_all = fixture_payload(include_str!(
            "fixtures/codex_collaboration_dot_spawn_agent_pretooluse_all.json"
        ));
        match evaluate_spawn_agent_guard(&guard, &namespaced_all).unwrap() {
            SpawnAgentGuardVerdict::Deny { reason } => {
                assert!(reason.contains("fork_turns"), "{reason}");
            }
            SpawnAgentGuardVerdict::Allow => panic!("expected deny for collaboration.spawn_agent all fixture"),
        }

        let bytes = fs::read(test_codex_binary()).expect("read pinned Codex binary");
        assert!(
            bytes
                .windows(b"spawn_agent".len())
                .any(|window| window == b"spawn_agent"),
            "pinned Codex binary must contain spawn_agent so the PreToolUse fixture name is not invented"
        );
    }

    #[test]
    fn spawn_agent_guard_denies_jj_config_and_tool_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path());

        let allowed_jj = json!({
            "tool_name": "Bash",
            "tool_input": {"command": "jj log -r @"}
        });
        assert_eq!(
            evaluate_spawn_agent_guard(&guard, &allowed_jj).unwrap(),
            SpawnAgentGuardVerdict::Allow
        );

        for command in [
            "jj log --config ui.paginate=never",
            "jj diff --config=ui.editor=true",
            "jj status --tool emacs",
            "jj log --tool=/bin/sh",
        ] {
            let payload = json!({"tool_name": "Bash", "tool_input": {"command": command}});
            match evaluate_spawn_agent_guard(&guard, &payload).unwrap() {
                SpawnAgentGuardVerdict::Deny { reason } => {
                    assert!(reason.contains("--config") || reason.contains("--tool"), "{reason}");
                }
                SpawnAgentGuardVerdict::Allow => panic!("expected deny for {command}"),
            }
        }
    }

    #[test]
    fn spawn_agent_wrapper_blocks_when_python3_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path());
        let empty_path = tmp.path().join("empty-path");
        fs::create_dir_all(&empty_path).unwrap();
        let payload = json!({"tool_name": "spawn_agent", "tool_input": {"fork_turns": "none"}});
        match evaluate_spawn_agent_guard_with_path(&guard, &payload, Some(empty_path.as_os_str())).unwrap() {
            SpawnAgentGuardVerdict::Deny { reason } => {
                assert!(
                    reason.contains("fail-closed") || reason.contains("Blocked"),
                    "missing python3 must fail closed, got {reason}"
                );
            }
            SpawnAgentGuardVerdict::Allow => panic!("missing python3 must not fail open"),
        }
    }

    #[test]
    fn materialize_attests_spawn_agent_hook_with_observer() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let workspace = tmp.path().join("session");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&workspace).unwrap();

        let wrapper_path = home.join("guards").join("00_spawn_agent_fork_turns.sh");
        fs::create_dir_all(wrapper_path.parent().unwrap()).unwrap();
        fs::write(&wrapper_path, "placeholder\n").unwrap();
        let config_path = home.join("config.toml");
        fs::write(&config_path, "placeholder\n").unwrap();
        let wrapper_abs = fs::canonicalize(&wrapper_path).unwrap();
        let (key, hash) = spawn_agent_trusted_hash(&config_path, &wrapper_abs);
        let observer = FakeObserver::new();
        observer.set(&key, "trusted", &hash);

        let attestation = materialize_coordinator_codex_home(&home, &workspace, &observer).unwrap();
        assert_eq!(attestation.hooks.len(), 1);
        assert_eq!(attestation.hooks[0].matcher.as_deref(), Some(SPAWN_AGENT_GUARD_MATCHER));
        assert_eq!(attestation.hooks[0].observed_trust_status, "trusted");
        let config = fs::read_to_string(home.join("config.toml")).unwrap();
        assert!(config.contains("approval_policy = \"on-request\""));
        assert!(config.contains("sandbox_mode = \"read-only\""));
        assert!(config.contains(&format!("project_doc_max_bytes = {}", project_doc_max_bytes())));
        assert!(config.contains("shell_snapshot = false"));
        assert!(config.contains("[shell_environment_policy]"));
        assert!(!config.contains("untrusted"));
        assert!(config.contains("matcher = \".*\""));
        let rules = fs::read_to_string(home.join("rules").join(EXECPOLICY_RULES_NAME)).unwrap();
        assert_eq!(rules, render_coordinator_codex_execpolicy());
        assert!(home.join(HOOK_TRUST_ATTESTATION_FILENAME).is_file());
        assert!(wrapper_path.is_file());
        assert!(home.join("guards").join("boss_guard_trace.py").is_file());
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
