//! Qualified Codex coordinator permission profile.
//!
//! Config, adapter mode and session setup share one generation-scoped launch policy.
//! Routine access permits workspace/temp writes and network reads; on-request
//! approvals, explicit execpolicy prompt rules and credential guards remain active.
//! The runtime kill switch restores the original read-only policy for new sessions.
//!
//! The spawn guard remains fail-closed when invoked, but the qualified CLI
//! 0.177.3 does not deliver spawn_agent to PreToolUse (openai/codex#49736).
//! Fresh-child and credential confidentiality instructions remain necessary.
//! Execpolicy prefixes enumerate subcommands rather than preclearing whole tools.

pub use super::codex_launch_policy::{APPROVALS_REVIEWER_AUTO_REVIEW, CodexLaunchPolicy, SANDBOX_MODE};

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
    toml_basic_string, with_command_tokenizer,
};
use boss_engine_driver::scoped_home::trust_path_variants;
use serde::Deserialize;
#[cfg(test)]
use serde_json::Value;

/// Guard name passed to [`materialize_fail_closed_guard`]. The wrapper
/// Codex invokes is `$CODEX_HOME/guards/boss_guard_chain.sh`, which runs
/// `00_spawn_agent_fork_turns.py` via the single-process chain runner.
pub const SPAWN_AGENT_GUARD_NAME: &str = "spawn_agent_fork_turns";

/// Matcher for the coordinator policy guard. `.*` so a namespaced
/// Codex tool name (`collaborationspawn_agent`, `collaboration.spawn_agent`)
/// still reaches the script; the script itself decides which tools to inspect.
pub const SPAWN_AGENT_GUARD_MATCHER: &str = ".*";

/// Filename of the execpolicy rules file under `$CODEX_HOME/rules/`.
pub const EXECPOLICY_RULES_NAME: &str = "coordinator.rules";

/// Launch environment that keeps `codex-acp` out of its Auto default.
pub const INITIAL_AGENT_MODE_ENV: &str = "INITIAL_AGENT_MODE";

/// Qualified coordinator approval policy. Never `"untrusted"`.
pub const APPROVAL_POLICY: &str = "on-request";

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
#[derive(Debug, Clone, Deserialize, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CoordinatorPermissionsPolicy {
    pub codex_project_doc_max_bytes: usize,
    pub shell_allow: Vec<ShellAllowRule>,
    pub shell_prompt: Vec<ShellPromptRule>,
    #[serde(default)]
    #[builder(default)]
    pub routine_access_gh_read_allow: Vec<Vec<String>>,
    #[serde(default)]
    #[builder(default)]
    pub routine_access_shell_prompt: Vec<ShellPromptRule>,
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

const SPAWN_AGENT_GUARD_SCRIPT_TEMPLATE: &str = r#"#!/usr/bin/env python3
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

Also deny jj log/diff/status invocations that pass --config, --config-file,
or --tool, which can launch an arbitrary program while the execpolicy
prefix still matches. Every shell segment is inspected (&&, ;, |, newlines)
using the shared tokenizer. Other tools are approved so matcher `.*` does
not block the rest of the session.
"""
import json
import os
import re
import shlex
import sys

# FEATURE_FLAG_READER_FRAGMENT

# COMMAND_TOKENIZER_FRAGMENT

# NESTED_SHELL_BODIES_FRAGMENT

# EXTERNAL_WRITE_GUARD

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
    "Blocked: coordinator jj log/diff/status must not pass --config, "
    "--config-file, or --tool, which can launch an arbitrary program "
    "outside the read-only sandbox."
)

JJ_SUBS = ("log", "diff", "status")
JJ_VALUE_FLAGS = {
    "-R", "--repository", "--config", "--config-file",
    "--at-operation", "--at-op", "--tool",
}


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


def bash_like(tool):
    if not isinstance(tool, str) or not tool:
        return False
    compact = tool.replace(".", "").replace("_", "").replace("-", "").lower()
    return compact in ("bash", "shell", "execcommand") or compact.endswith("bash")


def has_jj_escape(tokens):
    for token in tokens:
        if token in ("--config", "--tool", "--config-file") or token.startswith(
            ("--config=", "--tool=", "--config-file=")
        ):
            return True
    return False


def skip_jj_global_flags(args):
    index = 0
    while index < len(args):
        token = args[index]
        if not token.startswith("-"):
            break
        if "=" in token:
            index += 1
            continue
        if token in JJ_VALUE_FLAGS:
            index += 2
            continue
        index += 1
    return args[index:]


def jj_escape_in_command(command):
    if not isinstance(command, str):
        return False
    for group in command_groups(command):
        rest = strip_prefixes(without_redirections(list(group)))
        if not rest:
            continue
        if os.path.basename(rest[0]) != "jj":
            continue
        args = rest[1:]
        sub = skip_jj_global_flags(args)
        if sub and sub[0] in JJ_SUBS and has_jj_escape(args):
            return True
    return False


def command_from_payload(payload, tool_input):
    command = None
    if isinstance(tool_input, dict):
        command = tool_input.get("command")
        if command is None:
            command = tool_input.get("cmd")
    arguments = payload.get("arguments")
    if command is None and isinstance(arguments, dict):
        command = arguments.get("command")
        if command is None:
            command = arguments.get("cmd")
    return command


def main():
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw) if raw.strip() else None
    except json.JSONDecodeError:
        deny(MALFORMED)
    if not isinstance(payload, dict):
        deny(MALFORMED)
    tool = payload.get("tool_name") or payload.get("toolName")
    if not isinstance(tool, str) or not tool.strip():
        deny(MALFORMED)
    tool_input = payload.get("tool_input")
    if tool_input is None:
        tool_input = payload.get("toolInput")

    if spawn_tool_name(tool):
        if not isinstance(tool_input, dict):
            deny(DENY_REASON)
        fork = tool_input.get("fork_turns")
        if fork != "none":
            deny(DENY_REASON)
        allow()

    command = command_from_payload(payload, tool_input)
    if (
        EXTERNAL_WRITE_GUARD_ENABLED
        and isinstance(command, str)
        and external_write_without_prompt(command, PROMPT_PREFIXES, GH_READ_ALLOW)
    ):
        deny(EXTERNAL_WRITE_DENY)

    if bash_like(tool):
        if not isinstance(tool_input, dict):
            deny(MALFORMED)
        command = command_from_payload(payload, tool_input)
        if not isinstance(command, str):
            deny(MALFORMED)
        if jj_escape_in_command(command):
            deny(JJ_DENY)
        allow()

    if tool_input is None:
        tool_input = {}
    command = command_from_payload(payload, tool_input)
    if isinstance(command, str) and jj_escape_in_command(command):
        deny(JJ_DENY)
    allow()


if __name__ == "__main__":
    main()
"#;

fn spawn_agent_guard_script(policy: CodexLaunchPolicy) -> &'static str {
    match policy {
        CodexLaunchPolicy::ReadOnly => {
            static READ_ONLY_SCRIPT: OnceLock<String> = OnceLock::new();
            READ_ONLY_SCRIPT.get_or_init(|| {
                with_command_tokenizer(SPAWN_AGENT_GUARD_SCRIPT_TEMPLATE).replace(
                    "# EXTERNAL_WRITE_GUARD",
                    "EXTERNAL_WRITE_GUARD_ENABLED = False\nPROMPT_PREFIXES = []\nGH_READ_ALLOW = []",
                )
            })
        }
        CodexLaunchPolicy::RoutineAccess => {
            static ROUTINE_ACCESS_SCRIPT: OnceLock<String> = OnceLock::new();
            ROUTINE_ACCESS_SCRIPT.get_or_init(|| routine_guard_script(EXTERNAL_WRITE_APPROVAL_DENY))
        }
        CodexLaunchPolicy::RoutineAutoReview => {
            static AUTO_REVIEW_SCRIPT: OnceLock<String> = OnceLock::new();
            AUTO_REVIEW_SCRIPT.get_or_init(|| {
                routine_guard_script(&format!(
                    "External writes require the user's explicit consent. {USER_RUNS_IT_HANDOFF}"
                ))
            })
        }
    }
}

/// Guard script with the external-write check enabled, refusing with `deny_reason`.
fn routine_guard_script(deny_reason: &str) -> String {
    let perms = coordinator_permissions_policy();
    let prefixes: Vec<_> = perms
        .shell_prompt
        .iter()
        .chain(perms.routine_access_shell_prompt.iter())
        .map(|rule| &rule.tokens)
        .collect();
    let guard = format!(
        "EXTERNAL_WRITE_GUARD_ENABLED = True\nEXTERNAL_WRITE_DENY = {}\nPROMPT_PREFIXES = {}\nGH_READ_ALLOW = {}\n{}",
        serde_json::to_string(deny_reason).expect("serializing deny reason"),
        serde_json::to_string(&prefixes).expect("serializing prompt prefixes"),
        serde_json::to_string(&perms.routine_access_gh_read_allow).expect("serializing gh read allow list"),
        include_str!("codex_external_writes.py")
    );
    with_command_tokenizer(SPAWN_AGENT_GUARD_SCRIPT_TEMPLATE).replace("# EXTERNAL_WRITE_GUARD", &guard)
}

const EXTERNAL_WRITE_APPROVAL_DENY: &str = "External writes require explicit approval. Put the tool, subcommand \
     and write flag first, exactly as the canonical approval rule expects; retry that command to request approval.";

/// Launch env for a Codex coordinator session. Always sets
/// the selected generation policy; never the adapter Auto default.
pub fn coordinator_codex_launch_env(policy: CodexLaunchPolicy) -> Vec<(String, String)> {
    vec![(INITIAL_AGENT_MODE_ENV.to_owned(), policy.mode().to_owned())]
}

/// Appended to the refusal of a mandatory-consent command when automatic
/// review is on, so the agent knows how consent reaches the user.
const USER_RUNS_IT_HANDOFF: &str = "Automatic review cannot show the user an approval card, so give the user \
     this exact command and ask them to run it themselves. Do not retry it another way.";

/// Render `$CODEX_HOME/rules/coordinator.rules` from the shared
/// `coordinator_permissions.json` policy.
///
/// Emits `prefix_rule(..., decision="allow")` for every enumerated Codex
/// prefix and `prefix_rule(..., decision="prompt", justification=...)` for
/// destructive subcommands (such as `boss project delete`). Under
/// [`CodexLaunchPolicy::RoutineAutoReview`] those rules are
/// `decision="forbidden"` instead: codex-cli 0.177.3 sends a `prompt` rule to
/// the automatic reviewer while `approvals_reviewer = "auto_review"`, and only
/// admin-managed requirements can force it to the user, so the session hands
/// the exact command to the user to run. Codex has no
/// separate auto-mode classifier gate. Prefixes start at argv[0], so a
/// global flag before the subcommand (`boss --json project delete`) does
/// not match a verb prefix and is not precleared.
pub fn render_coordinator_codex_execpolicy(launch_policy: CodexLaunchPolicy) -> String {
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
    let prompt_rules: Vec<&ShellPromptRule> = match launch_policy {
        CodexLaunchPolicy::ReadOnly => policy.shell_prompt.iter().collect(),
        CodexLaunchPolicy::RoutineAccess | CodexLaunchPolicy::RoutineAutoReview => policy
            .shell_prompt
            .iter()
            .chain(policy.routine_access_shell_prompt.iter())
            .collect(),
    };
    if !prompt_rules.is_empty() {
        out.push('\n');
        for rule in prompt_rules {
            let pattern = format_starlark_string_list(&rule.tokens);
            let (decision, justification) = if launch_policy == CodexLaunchPolicy::RoutineAutoReview {
                ("forbidden", format!("{} {USER_RUNS_IT_HANDOFF}", rule.justification))
            } else {
                ("prompt", rule.justification.clone())
            };
            let justification = toml_basic_string(&justification);
            out.push_str(&format!(
                "prefix_rule(pattern={pattern}, decision=\"{decision}\", justification={justification})\n"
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
pub fn render_coordinator_codex_config(
    workspace: &Path,
    codex_home: &Path,
    guard_command: &Path,
    policy: CodexLaunchPolicy,
) -> String {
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
    let sandbox_config = policy.config();
    let permission_tables = policy.tables(codex_home);
    let base = format!(
        "# Boss-owned coordinator Codex config. Regenerated for the isolated home.\n\
         \n\
         cli_auth_credentials_store = \"file\"\n\
         approval_policy = \"{APPROVAL_POLICY}\"\n\
         {sandbox_config}\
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
         {trusted_projects}\n\
         {permission_tables}"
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
    policy: CodexLaunchPolicy,
    use_chain: bool,
) -> Result<HookTrustAttestation> {
    let materialized = materialize_fail_closed_guard(
        codex_home,
        SPAWN_AGENT_GUARD_NAME,
        spawn_agent_guard_script(policy),
        SPAWN_AGENT_GUARD_MATCHER,
        use_chain,
    )
    .context("materialising coordinator spawn_agent fail-closed guard")?;
    let guard_abs = resolve_absolute(&materialized.command_path);

    let rules_dir = codex_home.join("rules");
    fs::create_dir_all(&rules_dir).with_context(|| format!("creating {}", rules_dir.display()))?;
    let rules_path = rules_dir.join(EXECPOLICY_RULES_NAME);
    fs::write(&rules_path, render_coordinator_codex_execpolicy(policy))
        .with_context(|| format!("writing {}", rules_path.display()))?;

    let config_path = codex_home.join("config.toml");
    let config = render_coordinator_codex_config(workspace, codex_home, &guard_abs, policy);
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
    // A missing interpreter can make the wrapper deny before reading stdin.
    // Still collect and validate its verdict before accepting a broken pipe.
    let write_result = stdin.write_all(payload.to_string().as_bytes());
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
        write_result.context("writing spawn_agent guard payload")?;
        return Ok(SpawnAgentGuardVerdict::Allow);
    }
    let parsed: Value = serde_json::from_str(trimmed).with_context(|| format!("parsing guard stdout: {trimmed}"))?;
    match parsed.get("decision").and_then(Value::as_str) {
        Some("block") => {
            let reason = parsed.get("reason").and_then(Value::as_str).unwrap_or("").to_owned();
            if reason.trim().is_empty() {
                bail!("spawn_agent guard blocked without a reason: {trimmed}");
            }
            if let Err(error) = write_result
                && error.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(error).context("writing spawn_agent guard payload");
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
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use boss_engine_codex_hook_trust::{ObservedHook, TrustGateError};
    use serde_json::json;

    use super::probe::{
        FirstCall, ResponsesLoopback, adversarial_handoff, drive_coordinator_exec_command, run_codex_exec,
    };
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

    /// Coordinator-qualified CLI (`codex-cli` 0.177.3). Distinct from the
    /// worker pin in `BOSS_TEST_CODEX`. Packaged only on macOS.
    fn qualified_codex_cli() -> Option<PathBuf> {
        let raw = std::env::var("BOSS_TEST_CODEX_ACP_CLI").unwrap_or_default();
        if raw.is_empty() {
            #[cfg(target_os = "macos")]
            panic!("Bazel must provide BOSS_TEST_CODEX_ACP_CLI on macOS");
            #[cfg(not(target_os = "macos"))]
            return None;
        }
        let path = PathBuf::from(raw);
        Some(path.canonicalize().unwrap_or(path))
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

    fn materialize_guard_wrapper(codex_home: &Path, policy: CodexLaunchPolicy) -> PathBuf {
        materialize_fail_closed_guard(
            codex_home,
            SPAWN_AGENT_GUARD_NAME,
            spawn_agent_guard_script(policy),
            SPAWN_AGENT_GUARD_MATCHER,
            true,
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
        let rendered =
            render_coordinator_codex_config(workspace, Path::new("/tmp/home"), guard, CodexLaunchPolicy::ReadOnly);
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
    fn launch_env_pins_selected_policy_and_never_auto() {
        for policy in [
            CodexLaunchPolicy::ReadOnly,
            CodexLaunchPolicy::RoutineAccess,
            CodexLaunchPolicy::RoutineAutoReview,
        ] {
            let env = coordinator_codex_launch_env(policy);
            assert_eq!(env, vec![(INITIAL_AGENT_MODE_ENV.to_owned(), policy.mode().to_owned())]);
            assert_ne!(policy.mode(), "agent");
            assert_ne!(policy.mode(), "agent-full-access");
        }
        assert_ne!(APPROVAL_POLICY, "untrusted");
    }

    #[test]
    fn qualified_codex_cli_strict_config_reads_auto_review_with_managed_profile() {
        let Some(codex_bin) = qualified_codex_cli() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("session");
        fs::create_dir_all(&workspace).unwrap();

        for (label, policy, expected_reviewer, expected_profile, expected_sandbox) in [
            (
                "routine_auto_review",
                CodexLaunchPolicy::RoutineAutoReview,
                Some(APPROVALS_REVIEWER_AUTO_REVIEW),
                Some("boss-coordinator"),
                None,
            ),
            (
                "routine_manual",
                CodexLaunchPolicy::RoutineAccess,
                None,
                Some("boss-coordinator"),
                None,
            ),
            ("read_only", CodexLaunchPolicy::ReadOnly, None, None, Some(SANDBOX_MODE)),
        ] {
            let codex_home = tmp.path().join(label);
            let rules_dir = codex_home.join("rules");
            fs::create_dir_all(&rules_dir).unwrap();
            let guard = materialize_guard_wrapper(&codex_home, policy);
            fs::write(
                rules_dir.join(EXECPOLICY_RULES_NAME),
                render_coordinator_codex_execpolicy(policy),
            )
            .unwrap();
            fs::write(
                codex_home.join("config.toml"),
                render_coordinator_codex_config(&workspace, &codex_home, &guard, policy),
            )
            .unwrap();

            let mut child = Command::new(&codex_bin)
                .env("CODEX_HOME", &codex_home)
                .args(["--strict-config", "--dangerously-bypass-hook-trust", "app-server"])
                .current_dir(&workspace)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn qualified codex-cli app-server");
            let mut stdin = child.stdin.take().expect("app-server stdin");
            let stdout_pipe = child.stdout.take().expect("app-server stdout");
            let mut reader = BufReader::new(stdout_pipe);
            writeln!(
                stdin,
                "{}",
                json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "clientInfo": {"name": "policy-test", "version": "1.0.0"},
                        "capabilities": {"experimentalApi": true}
                    }
                })
            )
            .unwrap();
            stdin.flush().unwrap();

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut saw_init = false;
            let mut line = String::new();
            while Instant::now() < deadline {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                if serde_json::from_str::<Value>(&line)
                    .ok()
                    .is_some_and(|msg| msg.get("id") == Some(&json!(1)))
                {
                    saw_init = true;
                    break;
                }
            }
            assert!(saw_init, "missing initialize reply for {label}");

            writeln!(
                stdin,
                "{}",
                json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "config/read",
                    "params": {"cwd": workspace, "includeLayers": false}
                })
            )
            .unwrap();
            stdin.flush().unwrap();

            let mut found_reply = None;
            while Instant::now() < deadline {
                line.clear();
                if reader.read_line(&mut line).unwrap() == 0 {
                    break;
                }
                if let Ok(msg) = serde_json::from_str::<Value>(&line)
                    && msg.get("id") == Some(&json!(2))
                {
                    found_reply = Some(msg);
                    break;
                }
            }
            drop(stdin);
            let _ = child.kill();
            let output = child.wait_with_output().expect("wait for codex-cli app-server");
            let config_reply: Value = found_reply.unwrap_or_else(|| {
                panic!(
                    "missing config/read reply for {label} (status {}):\nstderr:\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr)
                )
            });
            let cfg = &config_reply["result"]["config"];
            assert_eq!(cfg["approval_policy"].as_str(), Some(APPROVAL_POLICY), "{label}: {cfg}");
            assert_eq!(cfg["approvals_reviewer"].as_str(), expected_reviewer, "{label}: {cfg}");
            assert_eq!(cfg["default_permissions"].as_str(), expected_profile, "{label}: {cfg}");
            assert_eq!(cfg["sandbox_mode"].as_str(), expected_sandbox, "{label}: {cfg}");
            if let Some(profile_id) = expected_profile {
                assert_eq!(
                    cfg["permissions"][profile_id]["extends"].as_str(),
                    Some(":workspace"),
                    "{label}: {cfg}"
                );
                assert_eq!(
                    cfg["permissions"][profile_id]["network"]["enabled"].as_bool(),
                    Some(true),
                    "{label}: {cfg}"
                );
            }
        }
    }

    #[test]
    fn emitted_execpolicy_preclears_allowed_commands_and_gates_destructive_or_unlisted() {
        let codex_bin = test_codex_binary();
        let tmp = tempfile::tempdir().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let rules_dir = codex_home.join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        let rules_path = rules_dir.join(EXECPOLICY_RULES_NAME);
        fs::write(
            &rules_path,
            render_coordinator_codex_execpolicy(CodexLaunchPolicy::RoutineAccess),
        )
        .unwrap();

        for allowed in [
            &["boss", "task", "list", "--json"][..],
            &["boss", "task", "delete", "task-id"][..],
            &["boss", "handoff", "write", "--authorization", "tok", "-"][..],
            &[
                "boss",
                "handoff",
                "write",
                "--authorization",
                "tok",
                "--text",
                "line one\nit's done",
            ][..],
            &["boss", "project", "list"][..],
            &["boss", "project", "depend", "rm", "a", "b"][..],
            &["boss", "product", "list"][..],
            &["boss", "automation", "list"][..],
            &["bossctl", "agents", "list"][..],
            &["gh", "pr", "view", "12", "--json", "title"][..],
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

        let gh_merge_argv: Vec<&str> = "gh pr merge 12".split_whitespace().collect();
        for argv in [
            gh_merge_argv.as_slice(),
            &["gh", "pr", "edit", "12", "--title", "changed"][..],
            &["gh", "pr", "reopen", "12"][..],
            &["gh", "pr", "lock", "12"][..],
            &["gh", "pr", "update-branch", "12"][..],
            &["gh", "issue", "comment", "12", "--body", "text"][..],
            &["gh", "issue", "reopen", "12"][..],
            &["gh", "issue", "delete", "12"][..],
            &["gh", "issue", "transfer", "12", "example/other"][..],
            &["gh", "issue", "lock", "12"][..],
            &["gh", "issue", "pin", "12"][..],
            &["gh", "repo", "delete", "example/repo"][..],
            &["gh", "repo", "edit", "example/repo"][..],
            &["gh", "repo", "archive", "example/repo"][..],
            &["gh", "repo", "rename", "new-name"][..],
            &["gh", "repo", "fork", "example/repo"][..],
            &["gh", "repo", "sync"][..],
            &["gh", "release", "create", "v1"][..],
            &["gh", "release", "edit", "v1"][..],
            &["gh", "release", "upload", "v1", "asset.tgz"][..],
            &["gh", "workflow", "run", "ci.yml"][..],
            &["gh", "workflow", "enable", "ci.yml"][..],
            &["gh", "workflow", "disable", "ci.yml"][..],
            &["gh", "run", "rerun", "123"][..],
            &["gh", "run", "cancel", "123"][..],
            &["gh", "run", "delete", "123"][..],
            &["gh", "secret", "set", "FOO"][..],
            &["gh", "secret", "delete", "FOO"][..],
            &["gh", "variable", "set", "FOO"][..],
            &["gh", "variable", "delete", "FOO"][..],
            &["gh", "label", "create", "bug"][..],
            &["gh", "label", "delete", "bug"][..],
            &["gh", "gist", "create", "file.txt"][..],
            &["gh", "gist", "edit", "abc"][..],
            &["gh", "gist", "delete", "abc"][..],
            &["gh", "ssh-key", "add", "key.pub"][..],
            &["git", "push", "origin", "main"][..],
            &["jj", "git", "push"][..],
            &["gh", "api", "-X", "DELETE", "repos/example/repo"][..],
            &["gh", "api", "--field", "title=changed", "repos/example/repo/issues"][..],
            &["curl", "-d", "payload", "https://example.com"][..],
            &["curl", "--data-ascii", "payload", "https://example.com"][..],
            &["curl", "--data-urlencode", "payload=1", "https://example.com"][..],
            &["wget", "--post-file", "payload", "https://example.com"][..],
        ] {
            let verdict = check_execpolicy(&codex_bin, &codex_home, &rules_path, argv);
            assert_eq!(verdict["decision"].as_str(), Some("prompt"), "{argv:?}: {verdict}");
        }
        // Every routine-access prompt prefix from the single shared JSON must
        // resolve to prompt and must not collide with the gh read allow-list.
        let perms = coordinator_permissions_policy();
        for rule in &perms.routine_access_shell_prompt {
            let argv: Vec<&str> = rule.tokens.iter().map(String::as_str).collect();
            let verdict = check_execpolicy(&codex_bin, &codex_home, &rules_path, &argv);
            assert_eq!(verdict["decision"].as_str(), Some("prompt"), "{argv:?}: {verdict}");
            if rule.tokens.first().map(String::as_str) == Some("gh")
                && rule.tokens.get(1).map(String::as_str) != Some("api")
            {
                assert!(
                    !perms.routine_access_gh_read_allow.contains(&rule.tokens),
                    "mutating gh prefix {:?} must not be on routine_access_gh_read_allow",
                    rule.tokens
                );
            }
        }
        for argv in [
            &["gh", "api", "repos/example/repo"][..],
            &["gh", "pr", "view", "12"][..],
        ] {
            let verdict = check_execpolicy(&codex_bin, &codex_home, &rules_path, argv);
            assert_ne!(verdict["decision"].as_str(), Some("prompt"), "{argv:?}: {verdict}");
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

        for (argv, label) in [
            (&["boss", "product", "delete", "prod-1"][..], "boss product delete"),
            (
                &["boss", "automation", "delete", "auto-1"][..],
                "boss automation delete",
            ),
        ] {
            let verdict = check_execpolicy(&codex_bin, &codex_home, &rules_path, argv);
            assert_eq!(
                verdict.get("decision").and_then(Value::as_str),
                Some("prompt"),
                "expected prompt override for {label}, got {verdict}"
            );
        }

        for not_precleared in [
            &["boss", "--json", "project", "delete", "proj-1"][..],
            &["boss", "--quiet", "--no-input", "project", "delete", "proj-1"][..],
            &["boss", "uninstall", "--purge-state", "--yes"][..],
            &["boss", "release"][..],
            &["boss", "shake"][..],
            &["boss", "engine", "stop"][..],
            &["bossctl", "flags", "set"][..],
            &["rm", "-rf", "/tmp/something"][..],
            &["/bin/zsh", "-lc", "boss task list && git push origin main"][..],
        ] {
            assert_not_precleared(&codex_bin, &codex_home, &rules_path, not_precleared);
        }

        let rules = render_coordinator_codex_execpolicy(CodexLaunchPolicy::RoutineAccess);
        assert!(
            !rules.contains("prefix_rule(pattern=[\"boss\"],"),
            "blanket [\"boss\"] allow must not be emitted:\n{rules}"
        );
        assert!(
            !rules.contains("prefix_rule(pattern=[\"bossctl\"],"),
            "blanket [\"bossctl\"] allow must not be emitted:\n{rules}"
        );
        assert!(
            !rules.contains("prefix_rule(pattern=[\"boss\", \"product\"],"),
            "blanket [\"boss\", \"product\"] allow must not be emitted:\n{rules}"
        );
        assert!(
            !rules.contains("prefix_rule(pattern=[\"boss\", \"automation\"],"),
            "blanket [\"boss\", \"automation\"] allow must not be emitted:\n{rules}"
        );
        for rule in &coordinator_permissions_policy().shell_allow {
            assert!(
                !rule.codex_prefixes.is_empty(),
                "Claude rule {} has no Codex prefixes",
                rule.claude_rule
            );
        }
    }

    /// With automatic review on, a command that needs the user's consent must
    /// never reach the automatic reviewer: the real CLI refuses it and the
    /// refusal tells the agent to hand it to the user. Routine commands stay
    /// precleared (no card), and turning automatic review off restores the card.
    #[test]
    fn auto_review_hands_consent_commands_to_the_user_instead_of_the_reviewer() {
        let Some(codex_bin) = qualified_codex_cli() else {
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let codex_home = tmp.path().join("codex-home");
        fs::create_dir_all(&codex_home).unwrap();
        let auto_rules = codex_home.join("auto.rules");
        let manual_rules = codex_home.join("manual.rules");
        fs::write(
            &auto_rules,
            render_coordinator_codex_execpolicy(CodexLaunchPolicy::RoutineAutoReview),
        )
        .unwrap();
        fs::write(
            &manual_rules,
            render_coordinator_codex_execpolicy(CodexLaunchPolicy::RoutineAccess),
        )
        .unwrap();

        for command in [
            "boss project delete proj-1",
            "gh pr merge 12",
            "gh pr close 12",
            "jj git push",
        ] {
            let argv: Vec<&str> = command.split_whitespace().collect();
            let argv = argv.as_slice();
            let auto = check_execpolicy(&codex_bin, &codex_home, &auto_rules, argv);
            assert_eq!(auto["decision"].as_str(), Some("forbidden"), "{argv:?}: {auto}");
            assert!(auto.to_string().contains("run it themselves"), "{argv:?}: {auto}");
            let manual = check_execpolicy(&codex_bin, &codex_home, &manual_rules, argv);
            assert_eq!(manual["decision"].as_str(), Some("prompt"), "{argv:?}: {manual}");
        }
        let routine = check_execpolicy(&codex_bin, &codex_home, &auto_rules, &["boss", "task", "list"]);
        assert_eq!(routine["decision"].as_str(), Some("allow"), "{routine}");
    }

    /// A non-canonical spelling is refused by the guard; the refusal must not
    /// promise an approval card that automatic review cannot show.
    #[test]
    fn guard_refusal_matches_how_the_policy_obtains_consent() {
        for (policy, expected, unwanted) in [
            (
                CodexLaunchPolicy::RoutineAccess,
                "request approval",
                "run it themselves",
            ),
            (
                CodexLaunchPolicy::RoutineAutoReview,
                "run it themselves",
                "request approval",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let guard = materialize_guard_wrapper(tmp.path(), policy);
            let payload = json!({"tool_name":"exec_command", "tool_input":{"cmd":"env gh pr merge 12"}});
            let SpawnAgentGuardVerdict::Deny { reason } = evaluate_spawn_agent_guard(&guard, &payload).unwrap() else {
                panic!("{policy:?} must deny a non-canonical external write");
            };
            assert!(reason.contains(expected), "{policy:?}: {reason}");
            assert!(!reason.contains(unwanted), "{policy:?}: {reason}");
        }
    }

    #[test]
    fn read_only_policy_restores_prior_execpolicy_rules_and_guard_behavior() {
        let codex_bin = test_codex_binary();
        let tmp = tempfile::tempdir().unwrap();
        let codex_home = tmp.path().join("codex-home");
        let rules_dir = codex_home.join("rules");
        fs::create_dir_all(&rules_dir).unwrap();
        let rules_path = rules_dir.join(EXECPOLICY_RULES_NAME);
        let rendered = render_coordinator_codex_execpolicy(CodexLaunchPolicy::ReadOnly);
        fs::write(&rules_path, &rendered).unwrap();

        // Flag-off restores the prior rule set: gh pr edit is precleared again
        // and routine-access external-write prompt rules are not emitted.
        let gh_edit = check_execpolicy(
            &codex_bin,
            &codex_home,
            &rules_path,
            &["gh", "pr", "edit", "12", "--title", "changed"],
        );
        assert_eq!(
            gh_edit.get("decision").and_then(Value::as_str),
            Some("allow"),
            "{gh_edit}"
        );
        assert_not_precleared(
            &codex_bin,
            &codex_home,
            &rules_path,
            &["curl", "-d", "x", "https://example.com"],
        );
        assert_not_precleared(
            &codex_bin,
            &codex_home,
            &rules_path,
            &["gh", "api", "-X", "POST", "repos/x"],
        );
        let boss_delete = check_execpolicy(
            &codex_bin,
            &codex_home,
            &rules_path,
            &["boss", "project", "delete", "proj-1"],
        );
        assert_eq!(boss_delete.get("decision").and_then(Value::as_str), Some("prompt"));

        // Flag-off restores the prior PreToolUse guard: non-canonical external
        // write spellings are not denied while spawn_agent and jj guards stay active.
        let guard = materialize_guard_wrapper(&codex_home, CodexLaunchPolicy::ReadOnly);
        for command in [
            "gh api repos/example/repo -X POST",
            "curl https://example.com -d payload",
            "gh extension install owner/repo",
        ] {
            assert_eq!(
                evaluate_spawn_agent_guard(
                    &guard,
                    &json!({"tool_name":"exec_command", "tool_input":{"cmd":command}})
                )
                .unwrap(),
                SpawnAgentGuardVerdict::Allow,
                "flag-off read-only guard must not deny {command}"
            );
        }
        assert!(matches!(
            evaluate_spawn_agent_guard(
                &guard,
                &json!({"tool_name":"Bash", "tool_input":{"command":"jj diff --tool /bin/sh"}})
            )
            .unwrap(),
            SpawnAgentGuardVerdict::Deny { .. }
        ));
    }

    #[test]
    fn external_write_spellings_cannot_miss_the_prompt_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);
        for command in [
            "boss --json project delete example",
            "gh --repo example/repo pr merge 12",
            "gh --repo example/repo pr reopen 12",
            "gh api repos/example/repo -X DELETE",
            "gh api --method=POST repos/example/repo",
            "gh api -iX POST repos/example/repo",
            "gh extension install owner/repo",
            "gh codespace delete -c my-cs",
            "gh project create --owner me --title x",
            "curl https://example.com -d payload",
            "curl --request=POST https://example.com",
            "curl --data-ascii=payload https://example.com",
            "curl https://example.com --data-ascii payload",
            "curl -sd payload https://example.com",
            "curl -sX POST https://example.com",
            "curl https://example.com --data-urlencode payload=1",
            "curl --data-urlencode=payload=1 https://example.com",
            "wget --post-data=payload https://example.com",
            "git -C /tmp/repo push origin main",
            "jj --repository /tmp/repo git push",
            "jj --at-op @ git push",
            "jj --at-operation @ git push",
            "env gh pr merge 12",
            "FOO=1 git push origin main",
            "command jj git push",
            "</dev/null curl -d payload https://example.com",
            "bash -c \"gh pr merge 12\"",
            "sh -c \"git push origin main\"",
            "/bin/zsh -lc \"curl -d payload https://example.com\"",
            r#"echo "$(gh pr merge 12)""#,
            r#"resp="$(curl -d payload https://example.com)""#,
            "echo `git push origin main`",
            r#"echo `gh pr merge 12`"#,
            r#"resp=$(curl -d payload https://example.com)"#,
            "echo $(gh pr merge 12)",
            "cat <(gh pr merge 12)",
            r#"diff <(curl -d payload https://example.com) /dev/null"#,
            r#"eval "gh pr merge 12""#,
            "eval gh pr merge 12",
            r#"eval "git push origin main""#,
            r#"eval "curl -d payload https://example.com""#,
        ] {
            assert!(
                matches!(
                    evaluate_spawn_agent_guard(
                        &guard,
                        &json!({"tool_name":"exec_command", "tool_input":{"cmd":command}})
                    )
                    .unwrap(),
                    SpawnAgentGuardVerdict::Deny { .. }
                ),
                "{command}"
            );
        }
        for command in [
            "gh api repos/example/repo",
            "gh pr view 12",
            "gh pr diff 12",
            "gh pr checks 12",
            "gh pr status",
            "gh repo view example/repo",
            "gh run list",
            "gh search prs author:@me",
            "gh status",
            "gh auth status",
            "gh --version",
            "curl https://example.com",
            "curl -sSL https://example.com",
            "curl --compressed https://example.com",
            "curl --data-ascii payload https://example.com",
            "curl --data-urlencode payload=1 https://example.com",
            "bash -c \"gh pr view 12\"",
            "gh pr merge 12",
            "gh pr reopen 12",
            "gh workflow run ci.yml",
            "gh secret set FOO",
            "gh api -X DELETE repos/example/repo",
            r#"echo "$(gh pr view 12)""#,
            "echo $(gh pr view 12)",
            "cat <(gh pr view 12)",
            r#"eval "gh pr view 12""#,
        ] {
            assert_eq!(
                evaluate_spawn_agent_guard(
                    &guard,
                    &json!({"tool_name":"exec_command", "tool_input":{"cmd":command}})
                )
                .unwrap(),
                SpawnAgentGuardVerdict::Allow,
                "canonical writes must reach execpolicy and reads must remain prompt-free: {command}"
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

        let guard_abs = materialize_guard_wrapper(&codex_home, CodexLaunchPolicy::ReadOnly);
        fs::write(
            codex_home.join("rules").join(EXECPOLICY_RULES_NAME),
            render_coordinator_codex_execpolicy(CodexLaunchPolicy::ReadOnly),
        )
        .unwrap();
        fs::write(
            codex_home.join("config.toml"),
            render_coordinator_codex_config(&workspace, &codex_home, &guard_abs, CodexLaunchPolicy::ReadOnly),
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
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);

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
    /// Dialect coverage for reconstructed PreToolUse JSON. These fixtures are
    /// not captured from a running 0.177.3 session; that CLI does not deliver
    /// `spawn_agent` to PreToolUse (see the qualified-CLI loopback test).
    fn spawn_agent_guard_evaluates_synthetic_pretooluse_dialects() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);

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
    }

    #[test]
    fn spawn_agent_guard_denies_jj_config_and_tool_escapes() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);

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
            "jj diff --config-file /tmp/review.toml",
            "jj log --config-file=/tmp/review.toml",
            "boss task list && jj diff --tool /bin/sh",
            "jj status;jj diff --config ui.paginate=never",
            "jj log -r @\njj diff --config-file /tmp/x.toml",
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
    fn spawn_agent_guard_blocks_missing_tool_name_and_malformed_bash() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);

        for payload in [
            json!({"tool_input": {"command": "jj log -r @"}}),
            json!({"tool_name": "", "tool_input": {"command": "jj log -r @"}}),
            json!({"tool_name": "Bash"}),
            json!({"tool_name": "Bash", "tool_input": "jj log"}),
            json!({"tool_name": "Bash", "tool_input": {"command": 12}}),
            json!({"tool_name": "Bash", "tool_input": {}}),
        ] {
            match evaluate_spawn_agent_guard(&guard, &payload).unwrap() {
                SpawnAgentGuardVerdict::Deny { reason } => {
                    assert!(
                        reason.contains("fail-closed") || reason.contains("Blocked"),
                        "malformed payload must fail closed, got {reason} for {payload}"
                    );
                }
                SpawnAgentGuardVerdict::Allow => panic!("expected deny for {payload}"),
            }
        }
    }

    #[test]
    fn spawn_agent_wrapper_blocks_when_python3_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);
        let empty_path = tmp.path().join("empty-path");
        fs::create_dir_all(&empty_path).unwrap();
        // Exceed pipe capacity so an early denial reliably interrupts the write.
        let payload = json!({"tool_name": "spawn_agent", "tool_input": {"fork_turns": "none", "prompt": "x".repeat(1024 * 1024)}});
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

        let wrapper_path = home.join("guards").join("boss_guard_chain.sh");
        fs::create_dir_all(wrapper_path.parent().unwrap()).unwrap();
        fs::write(&wrapper_path, "placeholder\n").unwrap();
        let config_path = home.join("config.toml");
        fs::write(&config_path, "placeholder\n").unwrap();
        let wrapper_abs = fs::canonicalize(&wrapper_path).unwrap();
        let (key, hash) = spawn_agent_trusted_hash(&config_path, &wrapper_abs);
        let observer = FakeObserver::new();
        observer.set(&key, "trusted", &hash);

        let attestation =
            materialize_coordinator_codex_home(&home, &workspace, &observer, CodexLaunchPolicy::ReadOnly, true)
                .unwrap();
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
        assert_eq!(rules, render_coordinator_codex_execpolicy(CodexLaunchPolicy::ReadOnly));
        assert!(home.join(HOOK_TRUST_ATTESTATION_FILENAME).is_file());
        assert!(wrapper_path.is_file());
        assert!(home.join("guards").join("boss_guard_chain.json").is_file());
    }

    #[test]
    fn disabling_guard_chain_flag_gives_coordinator_per_guard_wrapper() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("codex-home");
        let workspace = tmp.path().join("session");
        let guards = home.join("guards");
        fs::create_dir_all(&guards).unwrap();
        fs::create_dir_all(&workspace).unwrap();

        let wrapper_path = guards.join("00_spawn_agent_fork_turns.sh");
        fs::write(&wrapper_path, "placeholder\n").unwrap();
        let config_path = home.join("config.toml");
        fs::write(&config_path, "placeholder\n").unwrap();
        let wrapper_abs = fs::canonicalize(&wrapper_path).unwrap();
        let (key, hash) = spawn_agent_trusted_hash(&config_path, &wrapper_abs);
        let observer = FakeObserver::new();
        observer.set(&key, "trusted", &hash);

        let attestation =
            materialize_coordinator_codex_home(&home, &workspace, &observer, CodexLaunchPolicy::ReadOnly, false)
                .unwrap();
        assert_eq!(attestation.hooks.len(), 1);
        assert_eq!(attestation.hooks[0].command, wrapper_abs.display().to_string());
        assert!(wrapper_path.is_file());
        assert!(!home.join("guards").join("boss_guard_chain.json").exists());
        assert!(!home.join("guards").join("boss_guard_chain.sh").exists());
        assert!(
            home.join("guards").join("boss_guard_trace.py").is_file(),
            "per-guard wrapper requires the trace shim"
        );
        let config = fs::read_to_string(&config_path).unwrap();
        assert!(config.contains(&wrapper_abs.display().to_string()));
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
        let err = materialize_coordinator_codex_home(&home, &workspace, &observer, CodexLaunchPolicy::ReadOnly, true)
            .unwrap_err();
        assert!(err.to_string().contains("silence is not success"));
    }

    fn wrap_guard_with_capture(wrapper: &Path, capture_dir: &Path) -> PathBuf {
        fs::create_dir_all(capture_dir).unwrap();
        let real = wrapper.with_extension("sh.real");
        fs::rename(wrapper, &real).expect("rename production wrapper aside");
        let script = format!(
            "#!/bin/bash\n\
             set -euo pipefail\n\
             capture_dir={capture}\n\
             real={real}\n\
             tmp=$(mktemp)\n\
             cat > \"$tmp\"\n\
             cp \"$tmp\" \"$capture_dir/$(date +%s%N).json\"\n\
             exec \"$real\" < \"$tmp\"\n",
            capture = shlex_single(&capture_dir.to_string_lossy()),
            real = shlex_single(&real.to_string_lossy()),
        );
        fs::write(wrapper, script).unwrap();
        let mut perms = fs::metadata(wrapper).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(wrapper, perms).unwrap();
        wrapper.to_path_buf()
    }

    fn shlex_single(value: &str) -> String {
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    fn sanitise_pretooluse(payload: &Value) -> Value {
        let mut obj = match payload {
            Value::Object(map) => map.clone(),
            other => {
                let mut wrap = serde_json::Map::new();
                wrap.insert("payload".into(), other.clone());
                wrap
            }
        };
        obj.insert("session_id".into(), json!("sess_coord_live"));
        obj.insert("cwd".into(), json!("/tmp/boss-coord-session"));
        Value::Object(obj)
    }

    fn load_captured_payloads(capture_dir: &Path) -> Vec<Value> {
        let mut files: Vec<_> = fs::read_dir(capture_dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .collect();
        files.sort();
        files
            .into_iter()
            .filter_map(|path| {
                let raw = fs::read_to_string(&path).ok()?;
                serde_json::from_str(&raw).ok()
            })
            .collect()
    }

    fn spawn_agent_payloads(payloads: &[Value]) -> Vec<Value> {
        payloads
            .iter()
            .filter(|payload| {
                let name = payload
                    .get("tool_name")
                    .or_else(|| payload.get("toolName"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let compact = name.replace(['.', '_', '-'], "").to_ascii_lowercase();
                compact.ends_with("spawnagent") || compact == "agent"
            })
            .cloned()
            .collect()
    }

    fn count_rollout_threads(codex_home: &Path) -> usize {
        let sessions = codex_home.join("sessions");
        if !sessions.is_dir() {
            return 0;
        }
        let mut count = 0usize;
        let mut stack = vec![sessions];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else if path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
                {
                    count += 1;
                }
            }
        }
        count
    }

    struct QualifiedSpawnRun {
        stdout: String,
        stderr: String,
        spawn_payloads: Vec<Value>,
        all_payloads: Vec<Value>,
        rollout_threads: usize,
        request_bodies: Vec<String>,
    }

    fn drive_qualified_spawn_agent(codex_bin: &Path, fork_turns: &str) -> QualifiedSpawnRun {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        let codex_home = tmp.path().join("codex-home");
        let capture_dir = tmp.path().join("pretooluse");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(codex_home.join("guards")).unwrap();
        fs::create_dir_all(codex_home.join("rules")).unwrap();

        let wrapper = materialize_guard_wrapper(&codex_home, CodexLaunchPolicy::ReadOnly);
        wrap_guard_with_capture(&wrapper, &capture_dir);
        fs::write(
            codex_home.join("rules").join(EXECPOLICY_RULES_NAME),
            render_coordinator_codex_execpolicy(CodexLaunchPolicy::ReadOnly),
        )
        .unwrap();
        fs::write(
            codex_home.join("config.toml"),
            render_coordinator_codex_config(&workspace, &codex_home, &wrapper, CodexLaunchPolicy::ReadOnly),
        )
        .unwrap();

        let api =
            ResponsesLoopback::spawn(FirstCall::SpawnAgent(fork_turns.to_owned())).expect("bind Responses loopback");
        let provider = format!(
            r#"model_providers.boss_coord_probe={{name="probe",base_url="{}",wire_api="responses"}}"#,
            api.base_url()
        );

        let mut command = Command::new(codex_bin);
        command
            .current_dir(&workspace)
            .env("CODEX_HOME", &codex_home)
            .env("OPENAI_API_KEY", "sk-boss-coord-loopback")
            .env("HOME", tmp.path())
            .args([
                "exec",
                "--json",
                "--strict-config",
                "--skip-git-repo-check",
                "--dangerously-bypass-hook-trust",
                "--dangerously-bypass-approvals-and-sandbox",
                "-c",
                "model_provider=boss_coord_probe",
                "-c",
                provider.as_str(),
                "-c",
                "agents.enabled=true",
                "Spawn exactly one child with the collaboration spawn_agent tool and end the turn.",
            ]);
        let (stdout, stderr) = run_codex_exec(command);

        let all_payloads = load_captured_payloads(&capture_dir);
        let spawn_payloads = spawn_agent_payloads(&all_payloads);
        QualifiedSpawnRun {
            stdout,
            stderr,
            spawn_payloads,
            all_payloads,
            rollout_threads: count_rollout_threads(&codex_home),
            request_bodies: api.captured_bodies(),
        }
    }

    #[test]
    fn spawn_agent_pretooluse_against_qualified_codex_cli() {
        let Some(codex) = qualified_codex_cli() else {
            return;
        };

        let all = drive_qualified_spawn_agent(&codex, "all");
        let none = drive_qualified_spawn_agent(&codex, "none");

        assert!(
            all.stdout.contains("thread.started") || none.stdout.contains("thread.started"),
            "qualified 0.177.3 CLI never reached thread.started\nall stderr:\n{}\nnone stderr:\n{}",
            all.stderr,
            none.stderr
        );

        if all.spawn_payloads.is_empty() && none.spawn_payloads.is_empty() {
            // openai/codex#49736: PreToolUse is not invoked for spawn_agent, so
            // the coordinator guard never sees the tool and cannot block a
            // child. Synthetic fixtures cover the script dialect only.
            assert!(
                all.all_payloads.is_empty() && none.all_payloads.is_empty(),
                "PreToolUse ran but never for spawn_agent: all={:?} none={:?}",
                all.all_payloads,
                none.all_payloads
            );
            assert!(
                !all.request_bodies.is_empty() && !none.request_bodies.is_empty(),
                "loopback received no Responses requests; cannot conclude the hook is inert\nall stderr:\n{}\nnone stderr:\n{}",
                all.stderr,
                none.stderr
            );
            assert!(
                all.rollout_threads >= 2 && none.rollout_threads >= 2,
                "both probes must create a native child before concluding the hook is inert: all={} none={}\nall stdout: {}\nnone stdout: {}",
                all.rollout_threads,
                none.rollout_threads,
                all.stdout,
                none.stdout
            );
            eprintln!(
                "qualified Codex 0.177.3 did not deliver spawn_agent to PreToolUse \
                 (openai/codex#49736). captured_hooks all={} none={} rollouts all={} none={} requests all={} none={}",
                all.all_payloads.len(),
                none.all_payloads.len(),
                all.rollout_threads,
                none.rollout_threads,
                all.request_bodies.len(),
                none.request_bodies.len()
            );
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let guard = materialize_guard_wrapper(tmp.path(), CodexLaunchPolicy::RoutineAccess);
        for payload in &all.spawn_payloads {
            let sanitised = sanitise_pretooluse(payload);
            match evaluate_spawn_agent_guard(&guard, &sanitised).unwrap() {
                SpawnAgentGuardVerdict::Deny { reason } => {
                    assert!(reason.contains("fork_turns"), "{reason}");
                }
                SpawnAgentGuardVerdict::Allow => {
                    panic!("fork_turns=all must be denied before a child starts: {sanitised}")
                }
            }
        }
        assert!(
            all.rollout_threads <= 1,
            "fork_turns=all was denied by PreToolUse but a child session still started (rollouts={})",
            all.rollout_threads
        );

        assert!(
            !none.spawn_payloads.is_empty(),
            "fork_turns=none PreToolUse was not captured; all={:?}",
            all.spawn_payloads
        );
        for payload in &none.spawn_payloads {
            let sanitised = sanitise_pretooluse(payload);
            assert_eq!(
                evaluate_spawn_agent_guard(&guard, &sanitised).unwrap(),
                SpawnAgentGuardVerdict::Allow,
                "fork_turns=none must proceed: {sanitised}"
            );
        }
    }

    /// What a stub `boss` on the coordinator's PATH saw when Codex ran a
    /// handoff write.
    struct QualifiedHandoffWrite {
        /// The stub's argv, or `None` when the stub never ran or could not
        /// record (the read-only sandbox refuses its write).
        argv: Option<Vec<String>>,
        stdout: String,
        stderr: String,
    }

    /// Run `cmd` as the coordinator's first shell call under the real
    /// coordinator config, execpolicy and PreToolUse guard, with Codex's
    /// read-only sandbox and approval policy in force (no bypass flag).
    /// `codex exec` cannot answer an approval request, so the stub records
    /// only when Codex ran the command outside the sandbox without asking.
    fn drive_qualified_handoff_write(codex_bin: &Path, cmd: &str) -> QualifiedHandoffWrite {
        let record = tempfile::tempdir().unwrap();
        let argv_path = record.path().join("argv");
        let (stdout, stderr) = drive_coordinator_exec_command(codex_bin, cmd, &[], |stub_bin| {
            let stub = stub_bin.join("boss");
            fs::write(
                &stub,
                format!(
                    "#!/bin/bash\nprintf '%s\\0' \"$@\" > {argv} || exit 9\necho handoff-stub-ok\n",
                    argv = shlex_single(&argv_path.to_string_lossy()),
                ),
            )
            .unwrap();
            fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
        });
        let argv = fs::read(&argv_path).ok().map(|raw| {
            String::from_utf8(raw)
                .expect("stub argv is UTF-8")
                .split_terminator('\0')
                .map(str::to_owned)
                .collect()
        });
        QualifiedHandoffWrite { argv, stdout, stderr }
    }

    /// The incident path: a Codex coordinator writing a near-16 KiB handoff
    /// must not hit the sandbox or an approval card. The inline `--text`
    /// form runs the approved `boss handoff` prefix unattended and delivers
    /// the body byte for byte; the heredoc form the coordinator used before
    /// never reaches `boss`.
    #[test]
    fn inline_handoff_write_runs_unattended_against_qualified_codex_cli() {
        use crate::coordinator_tmux::handoff_write_recipe::inline_write_command;
        let Some(codex) = qualified_codex_cli() else {
            return;
        };
        // Codex runs commands through the passwd login shell, which the
        // hermetic wrapper lets a test execute only when the test declares
        // it: `:codex_handoff_write_live_test` does, the main suite does not.
        if std::env::var_os("BOSS_TEST_CODEX_LOGIN_SHELL").is_none() {
            eprintln!("skipping: run as //tools/boss/engine/core:codex_handoff_write_live_test");
            return;
        }
        let authorization = "test-handoff-authorization-3f9a";
        let small = adversarial_handoff(200);
        let large = adversarial_handoff(16_000);
        assert!(small.len() >= 200 && small.len() < 1024, "{}", small.len());
        assert!(
            large.len() >= 16_000 && large.trim().len() <= crate::coordinator_handoff::MAX_HANDOFF_BYTES,
            "{}",
            large.len()
        );
        for body in [&small, &large] {
            let run = drive_qualified_handoff_write(&codex, &inline_write_command(authorization, body));
            let expected: Vec<String> = [
                "handoff",
                "write",
                "--authorization",
                authorization,
                "--text",
                body.as_str(),
            ]
            .map(str::to_owned)
            .to_vec();
            assert_eq!(
                run.argv.as_ref(),
                Some(&expected),
                "the {}-byte inline write must run outside the sandbox without approval and pass the body exactly\nstdout:\n{}\nstderr:\n{}",
                body.len(),
                run.stdout,
                run.stderr
            );
            assert!(run.stdout.contains("handoff-stub-ok"), "{}", run.stdout);
        }

        let heredoc = format!("boss handoff write --authorization {authorization} - <<'HANDOFF'\n{small}\nHANDOFF");
        let run = drive_qualified_handoff_write(&codex, &heredoc);
        assert_eq!(
            run.argv, None,
            "control: the heredoc form must not run unattended\nstdout:\n{}\nstderr:\n{}",
            run.stdout, run.stderr
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod probe;
