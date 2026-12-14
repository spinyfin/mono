//! Grok hook wiring (design T-09): the `boss-event` progress forwarder plus
//! the five `PreToolUse` interception guards, both written into
//! `$GROK_HOME/hooks/` (never merged into the Claude worker settings file —
//! see [`crate::HookWiringDestination::DriverOwned`]).
//!
//! Restricted kinds (AnswerAgent, ReviewGuide, Progression) omit the Boss
//! launch guard because it refuses their bare `boss` spelling. They rely on
//! the deny-by-default allowlist plus `VARIABLE_BOSS_PROGRAM_GUARD_COMMAND`;
//! the launch guard remains armed for ordinary Grok workers.
//!
//! ## Why two different wiring shapes share this file
//!
//! The forwarder fires on every lifecycle event and hands its **raw** Grok
//! payload to the unmodified `boss-event` shim, exactly the shape
//! [`crate::claude::ClaudeDriver`] uses — `boss-event` is
//! schema-agnostic transport (it splices `_boss_run_id` and forwards bytes;
//! see `tools/boss/event-shim`), and the engine's per-driver
//! `normalize_progress_event` (design T-10, follow-on) is what decodes the
//! Grok dialect on the engine side. Canonicalising the payload here too
//! would make that follow-on normaliser a no-op rather than real work, and
//! would leave two different "canonical" shapes (the adapter's guess and
//! T-10's normaliser) that could silently drift apart.
//!
//! The five `PreToolUse` guards are different: they run **synchronously
//! in-hook** and decide whether the tool call proceeds, today, before T-10
//! exists. `driver/src/claude.rs`'s five guard scripts read Claude's
//! snake_case `tool_name`/`tool_input` and emit Claude's `{"decision":
//! "block"|"approve"}` vocabulary. Grok's native `PreToolUse` payload is
//! camelCase with different tool names, and — the load-bearing empirical
//! finding of
//! `tools/boss/docs/investigations/grok-pretooluse-decision-vocabulary-and-tool-name-map.md`
//! — Grok's `PreToolUse` does **not** honour Claude's `block`/`approve`
//! vocabulary at all; only `{"decision":"deny"}` or exit code 2 blocks, and
//! `{"decision":"block"}` is silently **fail-open** (Grok reserves `block`
//! for `Stop`/`SubagentStop` stop-gates instead). Wiring the five scripts to
//! Grok unmodified would therefore not "mostly work" — it would run every
//! guard, always approve, and look identical to a healthy configuration.
//!
//! [`GROK_HOOK_ADAPTER_SCRIPT`] is what makes the guards real: it sits in
//! front of each unchanged guard script, translating in both directions
//! (Grok payload → Boss canonical shape on the way in; Boss `block`/
//! `approve` → Grok `deny`/`allow` on the way out) so the five scripts named
//! in the design (`claude::BOSS_LAUNCH_GUARD_COMMAND`,
//! `claude::PR_REDIRECT_GUARD_COMMAND`, `claude::REVISION_PR_GUARD_COMMAND`,
//! plus the path guard and checkleft-push guard scripts materialised by
//! `core::worker_setup` and handed in via [`crate::PermissionInput`]) never
//! need a Grok-specific edit.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use boss_ssh_transport::shell_quote;
use serde_json::json;

use super::home::hooks_file_path;
#[cfg(test)]
use crate::claude::{BOSS_LAUNCH_GUARD_COMMAND, REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND, REVISION_PR_GUARD_COMMAND};
use crate::hook_guards::{guard_commands, write_executable};
use crate::{ProgressObservationConfig, ToolUseInterceptionConfig};

/// Filename of the canonicalisation adapter under `$GROK_HOME/hooks/`.
const ADAPTER_FILENAME: &str = "boss-grok-hook-adapter.py";

/// Every Grok hook lifecycle event Boss wires to the `boss-event` forwarder.
/// Matches the documented/observed event set (design §"The event / progress
/// stream") and mirrors Claude's own lifecycle event list. Failed and denied
/// calls (`PostToolUseFailure`, `PermissionDenied`) close the matching open
/// call; `StopFailure` and `StopCancelled` still forward as `Notification`.
const GROK_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionDenied",
    "Stop",
    "StopFailure",
    "StopCancelled",
    "Notification",
    "SessionEnd",
];

/// Per-handler timeout (seconds) for the passive `boss-event` progress
/// forwarder on every lifecycle event, including `Stop`.
///
/// Grok's hook runner **blocks the TUI** for the full duration of every
/// in-flight command hook (bundled user-guide §Hooks: "long-running hooks
/// block the UI"). When `timeout` is omitted, non-gate events default to 5s
/// but **`Stop` / `SubagentStop` default to 600s** — the budget intended for
/// real stop-*gates* that run builds/tests. Boss's forwarder is passive
/// observability, never a gate: it must not inherit that 600s ceiling, or a
/// wedged events socket / slow `boss-event` write freezes the pane after the
/// final assistant text is already on screen (empty prompt, no keystrokes,
/// residual `[hooks: 1]` chrome) while the engine may already have flipped
/// the slot to Ready from a partially-delivered Stop.
///
/// 15s covers `boss-event`'s full connect-retry schedule (~10.2s) plus
/// headroom for a small write. On timeout Grok fails open (turn ends; UI
/// returns) — correct for a non-gating forwarder. Keep in sync with
/// `tools/boss/event-shim`'s retry budget.
pub const FORWARDER_HOOK_TIMEOUT_SEC: u64 = 15;

/// The forwarder-only hooks map: every [`GROK_HOOK_EVENTS`] entry wired to
/// [`crate::hook_settings::forwarder_command`], matcher `*`. Returned both by
/// [`super::GrokDriver::progress_observation_wiring`] (so the capability's
/// declared wiring reflects what is actually installed) and used as the
/// starting point for [`write_hooks`], which appends the guard entries onto
/// the same `PreToolUse` array so the forwarder still observes every tool
/// call before any guard can block it — matching Claude's ordering.
pub fn forwarder_hooks_map(config: &ProgressObservationConfig) -> serde_json::Map<String, serde_json::Value> {
    let forward_hook = json!({
        "matcher": "*",
        "hooks": [{
            "type": "command",
            "command": crate::hook_settings::forwarder_command(config),
            // Explicit on every event — critical on Stop, which otherwise
            // inherits Grok's 600s stop-gate default and can freeze the pane.
            "timeout": FORWARDER_HOOK_TIMEOUT_SEC,
        }],
    });
    let mut hooks = serde_json::Map::new();
    for event in GROK_HOOK_EVENTS {
        hooks.insert((*event).to_owned(), json!([forward_hook.clone()]));
    }
    hooks
}

/// `PreToolUse` guard armed for the deny-by-default kinds (those the engine
/// launches with a forced permission mode; see
/// [`super::permissions::render_restricted_claude_settings`]).
///
/// Restricted Grok kinds are taught the bare `boss` spelling, because an
/// allow rule never matches a command whose program is a shell variable.
/// This guard is a belt for a command that still contains `$BOSS_BIN` or
/// `${BOSS_BIN}` anywhere (the taught form, an echo of the env, a chained
/// discovery snippet). Measured on grok 1.0.70: that shape is refused as
/// "not pre-approved" with no hint, and three attempts then end the turn.
/// The bare `boss` on `PATH` (the same launcher `BOSS_BIN` names) matches.
///
/// A `PreToolUse` hook runs before the permission rules, so this guard gets
/// to answer first and names the spelling to use; the worker's next call
/// uses `boss` and is admitted. It only ever refuses a command the
/// permission rules were about to refuse anyway, so it widens nothing, and
/// a payload it cannot read is passed through to those rules rather than
/// judged here.
///
/// Written without `"`, `$`, a backtick or a backslash-escape the shell
/// would consume: the script travels inside a double-quoted `python3 -c`.
pub(super) const VARIABLE_BOSS_PROGRAM_GUARD_COMMAND: &str = concat!(
    "python3 -c \"\n",
    "import json,re,sys\n",
    crate::render_review_guide_guard!("", ""),
    "def emit(d):\n",
    "    print(json.dumps(d))\n",
    "    sys.exit(0)\n",
    "try:\n",
    "    cmd=json.load(sys.stdin)['tool_input']['command']\n",
    "except Exception:\n",
    "    emit({'decision':'approve'})\n",
    "if isinstance(cmd,str) and effort_escalation_attempt(cmd) and effort_escalation_masked_command(cmd) is None:\n",
    "    emit({'decision':'block','reason':'Effort escalation requires one literal command with --level and --reason; no chaining or expansion.'})\n",
    "d=chr(36)\n",
    "if not isinstance(cmd,str) or not re.search(re.escape(d)+r'(BOSS_BIN\\b|[{]BOSS_BIN[}])',cmd):\n",
    "    emit({'decision':'approve'})\n",
    "emit({'decision':'block','reason':'Blocked: this session runs only pre-approved commands, ",
    "and a command that contains '+d+'BOSS_BIN or '+d+'{BOSS_BIN} cannot be matched against them. ",
    "Run the same command again with the literal word boss in place of every '+d+'BOSS_BIN, ",
    "without the quotes around it. boss is on PATH in this session and is the same CLI.'})\n",
    "\""
);

/// Write the canonicalisation adapter script and the full hooks wiring
/// (forwarder on every lifecycle event, adapter-wrapped guards on
/// `PreToolUse`) into `$GROK_HOME/hooks/`. Overwrites the provisional canary
/// [`super::home`] wrote at `provision_workspace` time. Returns the absolute
/// paths written (for [`crate::PermissionArtifacts::config_files`]).
///
/// `deny_by_default` arms [`VARIABLE_BOSS_PROGRAM_GUARD_COMMAND`] after the
/// shared guards, for the kinds launched without always-approve.
///
/// Refuses (rather than silently arming zero guards) if `guard_commands`
/// somehow returns empty — see [`Guard`]'s doc for why that should not
/// happen in practice; treated the same as Codex's `materialize_guards`
/// defensive check.
pub fn write_hooks(
    grok_home: &Path,
    obs_config: &ProgressObservationConfig,
    interception: &ToolUseInterceptionConfig,
    deny_by_default: bool,
) -> anyhow::Result<Vec<PathBuf>> {
    let hooks_dir = grok_home.join("hooks");
    fs::create_dir_all(&hooks_dir).with_context(|| format!("creating {}", hooks_dir.display()))?;

    let adapter_path = hooks_dir.join(ADAPTER_FILENAME);
    write_executable(&adapter_path, GROK_HOOK_ADAPTER_SCRIPT)?;

    let mut guards = guard_commands(interception);
    let mut artifacts = vec![adapter_path.clone()];
    if interception.is_reviewer {
        let reviewer_path = hooks_dir.join("boss-grok-reviewer-guard.py");
        write_executable(
            &reviewer_path,
            &super::reviewer::script(&obs_config.workspace_path, &obs_config.run_id)?,
        )?;
        guards.insert(
            0,
            crate::hook_guards::Guard {
                command: format!("python3 {}", shell_quote(&reviewer_path.display().to_string())),
                matcher: "*",
                timeout_sec: None,
                run_once: false,
            },
        );
        artifacts.push(reviewer_path);
    }
    if guards.is_empty() {
        bail!("GrokDriver refuses to arm zero PreToolUse guards (ToolUseInterception declared)");
    }
    if deny_by_default {
        // The launch guard refuses a bare `boss` PATH lookup and tells the
        // worker to name `"$BOSS_BIN"`. Under Grok that spelling is inert,
        // and this session's allowlist already admits the bare form. Drop
        // the launch guard so the redirect below is not immediately refused.
        guards.retain(|guard| guard.command != crate::claude::BOSS_LAUNCH_GUARD_COMMAND);
        guards.push(crate::hook_guards::Guard {
            command: VARIABLE_BOSS_PROGRAM_GUARD_COMMAND.to_owned(),
            matcher: "Bash",
            timeout_sec: None,
            run_once: false,
        });
    }

    let mut hooks = forwarder_hooks_map(obs_config);
    let pre_tool_use = hooks
        .entry("PreToolUse".to_owned())
        .or_insert_with(|| serde_json::Value::Array(Vec::new()))
        .as_array_mut()
        .expect("PreToolUse hook entry is always inserted as a JSON array");
    for guard in guards {
        // Canonicalise first, then wrap the inner guard so a denial still
        // forwards a terminal call without changing the adapter prefix the
        // hook runner invokes.
        let wrapped_command = format!(
            "{adapter} {guard}",
            adapter = shell_quote(&adapter_path.display().to_string()),
            guard = shell_quote(&crate::guard_with_call_completion(&guard.command, obs_config)),
        );
        let mut hook = json!({
            "type": "command",
            "command": wrapped_command,
        });
        if let Some(timeout) = guard.timeout_sec {
            hook["timeout"] = json!(timeout);
        }
        pre_tool_use.push(json!({
            "matcher": guard.matcher,
            "hooks": [hook],
        }));
    }

    let hooks_value = json!({"hooks": hooks});
    let hooks_path = hooks_file_path(grok_home);
    fs::write(&hooks_path, serde_json::to_string_pretty(&hooks_value)?)
        .with_context(|| format!("writing {}", hooks_path.display()))?;

    artifacts.insert(0, hooks_path);
    Ok(artifacts)
}

/// The driver-owned canonicalisation adapter (design T-09 / A-2).
///
/// Invoked as `<adapter> <guard-command>` (one argv, the guard's own full
/// shell command line, e.g. `BOSS_DATA_DIR=... python3 /path/to/guard.py` or
/// `python3 -c "..."`) with Grok's raw `PreToolUse` payload on stdin. See the
/// module docs for why this exists and why it is scoped to the guard path
/// only (not the progress forwarder).
///
/// Fails **closed** (emits `{"decision":"deny", ...}` and logs to stderr)
/// whenever it cannot positively canonicalise the invocation or the guard's
/// output: wrong/absent Grok hook identity, a stdin payload that is not a
/// JSON object, a guard exit that produces no parseable decision. Passing an
/// unrecognised payload through unmodified — or defaulting to allow — is
/// exactly the silent guardrail-loss failure mode this adapter exists to
/// prevent (see the fail-open matrix in the decision-vocabulary
/// investigation: Grok's own `PreToolUse` is fail-open on crash/timeout/
/// malformed-output, same as Claude's production posture, and this adapter
/// must not add a *second* fail-open path on top of that).
const GROK_HOOK_ADAPTER_SCRIPT: &str = r#"#!/usr/bin/env python3
"""Grok PreToolUse guard-script canonicalisation adapter (design T-09).

Boss's five PreToolUse guard scripts are written for Claude Code's hook
dialect: snake_case keys (tool_name, tool_input, ...), Claude tool names
(Bash, Write, Edit, ...), and a {"decision": "block"|"approve"} vocabulary.

Grok's native PreToolUse payload is camelCase (toolName, toolInput, ...)
with different tool names (run_terminal_command, write, search_replace),
and -- the load-bearing empirical finding this adapter exists to act on --
Grok's PreToolUse does NOT honour Claude's block/approve vocabulary at all:
only {"decision":"deny"} or exit code 2 blocks, and {"decision":"block"} is
silently fail-open (Grok reserves "block" for Stop/SubagentStop stop-gates
instead). See tools/boss/docs/investigations/
grok-pretooluse-decision-vocabulary-and-tool-name-map.md.

This script sits in front of an UNCHANGED guard command (argv[1], a full
shell command line) so the five guard scripts never need a Grok-specific
edit: it rewrites Grok's payload into Boss's canonical shape, feeds it to
the guard on stdin, and translates the guard's block/approve decision into
Grok's deny/allow vocabulary.

Fails CLOSED (deny) -- never approve -- whenever it cannot positively
canonicalise the invocation: wrong/absent Grok hook identity, a payload
that is not a JSON object, or a guard result it cannot parse as a known
decision. A silently-approved unrecognised invocation is exactly the
guardrail-loss failure mode this adapter exists to prevent.
"""
import json
import os
import subprocess
import sys

# Grok's snake_case hookEventName values -> Boss's canonical PascalCase
# hook_event_name. Superset of the events Boss currently wires; an
# unrecognised value passes through unchanged (this only affects the
# hook_event_name field a guard could branch on -- none of Boss's five
# guards do -- never the deny/approve decision path itself).
EVENT_NAME_MAP = {
    "session_start": "SessionStart",
    "user_prompt_submit": "UserPromptSubmit",
    "pre_tool_use": "PreToolUse",
    "post_tool_use": "PostToolUse",
    "stop": "Stop",
    "notification": "Notification",
    "session_end": "SessionEnd",
    "post_tool_use_failure": "PostToolUseFailure",
    "permission_denied": "PermissionDenied",
    "stop_failure": "StopFailure",
    "subagent_start": "SubagentStart",
    "subagent_stop": "SubagentStop",
    "pre_compact": "PreCompact",
    "post_compact": "PostCompact",
}

# Empirically confirmed on the wire (grok-pretooluse-decision-vocabulary-
# and-tool-name-map.md, Part 2). Only these three transfer; every other
# toolName is left as-is. That is the safe default: a guard that keys on
# tool_name == "Bash" simply does not match an unmapped name (early-approves
# that tool the same way it would for any other non-Bash tool), and the
# path guard's file_path/notebook_path/path checks do not depend on the
# tool name at all.
TOOL_NAME_MAP = {
    "run_terminal_command": "Bash",
    "write": "Write",
    "search_replace": "Edit",
}

RENAME_MAP = {
    "sessionId": "session_id",
    "toolInput": "tool_input",
    "toolResult": "tool_response",
    "stopHookActive": "stop_hook_active",
    "transcriptPath": "transcript_path",
    "permissionMode": "permission_mode",
}


def fail_closed(reason):
    sys.stderr.write("boss-grok-hook-adapter: DENY (fail-closed): %s\n" % (reason,))
    sys.stdout.write(json.dumps({"decision": "deny", "reason": reason}))
    sys.exit(0)


def canonicalise(payload):
    out = dict(payload)

    if "hookEventName" in out:
        raw_event = out.pop("hookEventName")
        out["hook_event_name"] = EVENT_NAME_MAP.get(raw_event, raw_event)

    if "toolName" in out:
        raw_tool = out.pop("toolName")
        out["tool_name"] = TOOL_NAME_MAP.get(raw_tool, raw_tool)

    for camel, snake in RENAME_MAP.items():
        if camel in out:
            out[snake] = out.pop(camel)

    return out


def translate_decision(raw_stdout, guard_exit_code):
    """Boss guard vocabulary (block/approve) -> Grok PreToolUse vocabulary
    (deny/allow). Anything else -- unparseable output, a decision string
    that is not block/approve/deny/allow -- fails closed."""
    try:
        decision_obj = json.loads(raw_stdout)
    except Exception:
        fail_closed("guard produced non-JSON stdout (exit=%s): %r" % (guard_exit_code, raw_stdout[:500]))

    decision = decision_obj.get("decision") if isinstance(decision_obj, dict) else None
    reason = decision_obj.get("reason") if isinstance(decision_obj, dict) else None

    if decision == "block":
        out = {"decision": "deny"}
        if reason is not None:
            out["reason"] = reason
        sys.stdout.write(json.dumps(out))
        sys.exit(0)

    if decision == "approve":
        sys.stdout.write(json.dumps({"decision": "allow"}))
        sys.exit(0)

    if decision in ("deny", "allow"):
        # Already Grok-native vocabulary (not emitted by Boss's five guards
        # today, but the adapter contract says pass it through unchanged).
        sys.stdout.write(json.dumps(decision_obj))
        sys.exit(0)

    fail_closed("guard emitted unrecognised decision %r (exit=%s)" % (decision, guard_exit_code))


def main():
    if len(sys.argv) != 2:
        fail_closed("adapter invoked without exactly one guard-command argument")

    guard_command = sys.argv[1]

    # Identity: this adapter must run only under a genuine Grok hook
    # invocation. Grok's hook runner injects these four values. Never key on
    # CLAUDE_PROJECT_DIR: Grok also exports that for its own native hooks.
    hook_identity = (
        os.environ.get("GROK_HOOK_EVENT"),
        os.environ.get("GROK_HOOK_NAME"),
        os.environ.get("GROK_SESSION_ID"),
        os.environ.get("GROK_WORKSPACE_ROOT"),
    )
    if not all(hook_identity):
        fail_closed(
            "GROK_HOOK_EVENT / GROK_HOOK_NAME / GROK_SESSION_ID / "
            "GROK_WORKSPACE_ROOT not present in the hook environment; "
            "refusing to run an interception guard outside a recognised Grok hook invocation"
        )

    raw_stdin = sys.stdin.read()
    try:
        payload = json.loads(raw_stdin)
    except Exception:
        fail_closed("stdin payload was not valid JSON: %r" % (raw_stdin[:500],))

    if not isinstance(payload, dict):
        fail_closed("stdin payload was not a JSON object")

    canonical = canonicalise(payload)

    # The guard command is an unmodified Boss guard invocation string (e.g.
    # "BOSS_DATA_DIR=... python3 /path/to/guard.py" or a `python3 -c "..."`
    # inline command) -- it needs a shell to apply its own env-var prefix or
    # quoting, exactly as it would if Claude's hook runner invoked it
    # directly. No timeout is imposed here beyond whatever the outer Grok
    # hook runner enforces: the checkleft push guard already carries its own
    # two-hour internal timeout budget and fails open on its own terms;
    # an adapter-imposed shorter timeout would cut that budget short and
    # fail-closed a guard that was about to fail open correctly on its own.
    try:
        result = subprocess.run(
            ["/bin/sh", "-c", guard_command],
            input=json.dumps(canonical),
            capture_output=True,
            text=True,
        )
    except Exception as exc:
        fail_closed("failed to exec guard command: %r" % (exc,))
        return

    if result.stderr:
        sys.stderr.write(result.stderr)

    translate_decision(result.stdout, result.returncode)


if __name__ == "__main__":
    main()
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude::{PR_REDIRECT_GUARD_COMMAND, PR_REDIRECT_REVISION_ENV};

    fn interception_config(overrides: impl FnOnce(&mut ToolUseInterceptionConfig)) -> ToolUseInterceptionConfig {
        let mut config = ToolUseInterceptionConfig {
            feature_flags_path: None,
            data_dir: None,
            path_guard_script: None,
            checkleft_guard_script: None,
            git_store_guard_script: None,
            is_revision: false,
            is_standard_worker: true,
            is_reviewer: false,
            is_review_guide: false,
            disable_ci_polling_guard: false,
            run_id: Some("run-1".into()),
            workspace_path: Some(PathBuf::from("/tmp/ws")),
        };
        overrides(&mut config);
        config
    }

    #[test]
    fn guard_commands_always_includes_boss_launch_guard() {
        let config = interception_config(|c| c.is_standard_worker = false);
        let guards = guard_commands(&config);
        assert_eq!(
            guards.len(),
            2,
            "boss-launch + github-repo-admin guards should fire: {config:?}"
        );
        assert_eq!(guards[0].command, BOSS_LAUNCH_GUARD_COMMAND);
        assert_eq!(guards[0].matcher, "Bash");
        assert!(guards[1].command.contains(crate::github_repo_admin_guard::GUARD_MARKER));
        assert_eq!(guards[1].matcher, "Bash");
    }

    #[test]
    fn guard_commands_full_local_standard_worker_set() {
        let config = interception_config(|c| {
            c.data_dir = Some(PathBuf::from("/tmp/boss-data"));
            c.path_guard_script = Some(PathBuf::from("/tmp/settings/boss-path-guard.py"));
            c.checkleft_guard_script = Some(PathBuf::from("/tmp/settings/boss-checkleft-push-guard.py"));
        });
        let guards = guard_commands(&config);
        assert_eq!(
            guards.len(),
            6,
            "CI + path + launch + github-repo-admin + pr-redirect + checkleft: {config:?}"
        );
        assert!(guards[0].command.contains("BOSS_DATA_DIR="));
        assert!(guards[0].command.contains("boss-path-guard.py"));
        assert_eq!(guards[0].matcher, "*");
        assert_eq!(guards[1].command, BOSS_LAUNCH_GUARD_COMMAND);
        assert!(guards[2].command.contains(crate::github_repo_admin_guard::GUARD_MARKER));
        assert_eq!(guards[3].command, PR_REDIRECT_GUARD_COMMAND);
        assert!(guards[4].command.contains("boss-checkleft-push-guard.py"));
        assert_eq!(
            guards[4].timeout_sec,
            Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS),
            "checkleft hook must outlive a contended Bazel compile"
        );
        assert!(
            guards.iter().take(4).all(|g| g.timeout_sec.is_none()),
            "ordinary guards retain the CLI default timeout"
        );
    }

    #[test]
    fn guard_commands_places_git_store_guard_after_the_path_guard() {
        let config = interception_config(|c| {
            c.data_dir = Some(PathBuf::from("/tmp/boss-data"));
            c.path_guard_script = Some(PathBuf::from("/tmp/settings/boss-path-guard.py"));
            c.git_store_guard_script = Some(PathBuf::from("/tmp/settings/boss-git-store-guard.py"));
        });
        let guards = guard_commands(&config);
        assert_eq!(
            guards.len(),
            6,
            "CI + path + git store + launch + github-repo-admin + pr-redirect: {config:?}"
        );
        assert!(
            guards[1].command.contains("BOSS_WORKSPACE='/tmp/ws'"),
            "{}",
            guards[1].command
        );
        assert!(
            guards[1]
                .command
                .contains("python3 '/tmp/settings/boss-git-store-guard.py'"),
            "{}",
            guards[1].command
        );
        assert_eq!(guards[1].matcher, "Bash");
        assert_eq!(guards[2].command, BOSS_LAUNCH_GUARD_COMMAND);
    }

    /// Acceptance: the shared-source-store gate, reached through the
    /// unmodified Grok adapter with a raw `run_terminal_command` payload,
    /// refuses the incident shapes and lets read-only git through.
    #[test]
    fn git_store_guard_refuses_store_writes_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let layout = crate::git_store_guard::tests::cube_layout();
        let config = interception_config(|c| {
            c.git_store_guard_script = Some(layout.script.clone());
            c.workspace_path = Some(layout.workspace.clone());
            c.is_standard_worker = false;
        });
        let guards = guard_commands(&config);
        let guard = guards
            .iter()
            .find(|g| g.command.contains(crate::git_store_guard::GIT_STORE_GUARD_SCRIPT_NAME))
            .expect("shared-source-store guard must be armed");
        let adapter_path = write_adapter_script(layout.dir.path());
        let store = layout.store.display().to_string();
        let decide = |command: String| -> (String, String) {
            let payload = json!({
                "hookEventName": "pre_tool_use",
                "sessionId": "s-1",
                "cwd": layout.workspace.display().to_string(),
                "toolName": "run_terminal_command",
                "toolInput": {"command": command},
            });
            let (code, stdout, stderr) = run_adapter(&adapter_path, &guard.command, &payload, true);
            assert_eq!(code, 0, "stderr={stderr}");
            let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
            (
                decision["decision"].as_str().unwrap_or_default().to_owned(),
                decision["reason"].as_str().unwrap_or_default().to_owned(),
            )
        };
        for command in [
            format!("GIT_DIR={store}/.git git fetch --depth=200 origin main"),
            format!("cd {store} && git fetch --depth=200 origin main"),
            format!("git -C {store} checkout main"),
        ]
        .into_iter()
        .chain(crate::git_store_guard::tests::bypass_commands(&layout))
        {
            let (decision, reason) = decide(command.clone());
            assert_eq!(decision, "deny", "{command}: {reason}");
            assert!(reason.contains("jj"), "{command}: {reason}");
        }
        for command in [
            format!("git --git-dir {store}/.git log -1"),
            format!("GIT_DIR={store}/.git git show HEAD:README.md"),
            "jj git fetch".to_owned(),
        ]
        .into_iter()
        .chain(crate::git_store_guard::tests::approved_commands(&layout))
        {
            let (decision, reason) = decide(command.clone());
            assert_eq!(decision, "allow", "{command}: {reason}");
        }
    }

    #[test]
    fn guard_commands_revision_appends_revision_guard() {
        let config = interception_config(|c| c.is_revision = true);
        let guards = guard_commands(&config);
        assert_eq!(
            guards.len(),
            5,
            "CI + launch + github-repo-admin + pr-redirect + revision: {config:?}"
        );
        assert!(
            guards[2].command.starts_with(&format!("{PR_REDIRECT_REVISION_ENV}=1 ")),
            "revision PR-redirect must set {PR_REDIRECT_REVISION_ENV}: {}",
            guards[2].command
        );
        assert_eq!(guards[3].command, REVISION_PR_GUARD_COMMAND);
    }

    #[test]
    fn review_guide_worker_gets_the_exact_command_guard() {
        let config = interception_config(|c| {
            c.is_standard_worker = false;
            c.is_review_guide = true;
        });
        let guards = guard_commands(&config);
        assert_eq!(guards.len(), 3, "launch + github-repo-admin + review-guide: {config:?}");
        assert_eq!(guards[0].command, BOSS_LAUNCH_GUARD_COMMAND);
        assert_eq!(guards[2].matcher, ".*");
        assert!(
            guards[2].command.contains("def allowed(payload)"),
            "review-guide guard must be the exact-command allowlist: {}",
            guards[2].command
        );

        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());
        for command in [
            "\"$BOSS_BIN\" propose review-guide --body '# Guide'",
            "boss propose review-guide --body '# Guide'",
        ] {
            let approve = json!({
                "hookEventName": "pre_tool_use",
                "toolName": "run_terminal_command",
                "toolInput": {"command": command},
            });
            let (code, stdout, _stderr) = run_adapter(&adapter_path, &guards[2].command, &approve, true);
            assert_eq!(code, 0);
            let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
            assert_eq!(
                decision["decision"], "allow",
                "literal submission must pass ({command}): {stdout}"
            );
        }

        let blocked = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "jj log"},
        });
        let (code, stdout, _stderr) = run_adapter(&adapter_path, &guards[2].command, &blocked, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(decision["decision"], "deny", "non-submission must be blocked: {stdout}");
    }

    #[test]
    fn reviewer_gets_the_shared_static_analysis_guard() {
        let config = interception_config(|c| {
            c.is_standard_worker = false;
            c.is_reviewer = true;
        });
        let guards = guard_commands(&config);
        assert_eq!(
            guards.len(),
            3,
            "launch + github-repo-admin + reviewer guard: {config:?}"
        );
        assert_eq!(guards[2].command, REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND);
        assert_eq!(guards[2].matcher, "Bash");
    }

    #[test]
    fn github_repo_admin_guard_refuses_writes_and_honors_kill_switch_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let config = interception_config(|c| {
            c.data_dir = Some(tmp.path().to_path_buf());
            c.feature_flags_path = Some(tmp.path().join("feature-flags.toml"));
            c.is_standard_worker = false;
        });
        let guards = guard_commands(&config);
        let guard = guards
            .iter()
            .find(|g| g.command.contains(crate::github_repo_admin_guard::GUARD_MARKER))
            .expect("github_repo_admin_guard must be armed");
        let adapter_path = write_adapter_script(tmp.path());
        let decide = |command: &str| -> (String, String) {
            let payload = json!({
                "hookEventName": "pre_tool_use",
                "sessionId": "s-gh-admin",
                "cwd": tmp.path().display().to_string(),
                "toolName": "run_terminal_command",
                "toolInput": {"command": command},
            });
            let (code, stdout, stderr) = run_adapter(&adapter_path, &guard.command, &payload, true);
            assert_eq!(code, 0, "stderr={stderr}");
            let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
            (
                decision["decision"].as_str().unwrap_or_default().to_owned(),
                decision["reason"].as_str().unwrap_or_default().to_owned(),
            )
        };
        let (decision, reason) = decide("gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true");
        assert_eq!(decision, "deny", "{reason}");
        assert!(reason.contains("repo owner"), "{reason}");

        let (decision, reason) = decide("gh api repos/spinyfin/mono/branches/main/protection");
        assert_eq!(decision, "allow", "{reason}");

        std::fs::write(
            tmp.path().join("feature-flags.toml"),
            "github_repo_admin_guard = false\n",
        )
        .unwrap();
        let (decision, reason) = decide("gh api -X PUT repos/spinyfin/mono/branches/main/protection -F strict=true");
        assert_eq!(decision, "allow", "{reason}");
    }

    #[test]
    fn forwarder_hooks_map_covers_every_lifecycle_event() {
        let config = ProgressObservationConfig {
            events_socket_path: PathBuf::from("/tmp/events.sock"),
            lease_id: "lease-1".into(),
            run_id: "run-1".into(),
            workspace_path: PathBuf::from("/tmp/ws"),
            forwarder_binary: PathBuf::from("/tmp/boss-event"),
        };
        let hooks = forwarder_hooks_map(&config);
        for event in GROK_HOOK_EVENTS {
            assert!(hooks.contains_key(*event), "missing forwarder wiring for {event}");
            let entry = &hooks[*event][0];
            let command = entry["hooks"][0]["command"].as_str().unwrap();
            assert!(command.contains("BOSS_RUN_ID='run-1'"), "{command}");
            assert!(command.contains("/tmp/boss-event"), "{command}");
            // Passive forwarder must never inherit Stop's 600s gate default.
            let timeout = entry["hooks"][0]["timeout"].as_u64();
            assert_eq!(
                timeout,
                Some(FORWARDER_HOOK_TIMEOUT_SEC),
                "{event} forwarder missing short timeout (got {timeout:?})"
            );
        }
    }

    #[test]
    fn write_hooks_writes_adapter_and_wraps_every_guard() {
        let tmp = tempfile::TempDir::new().unwrap();
        let grok_home = tmp.path().join("grok-home");
        fs::create_dir_all(&grok_home).unwrap();

        let obs_config = ProgressObservationConfig {
            events_socket_path: PathBuf::from("/tmp/events.sock"),
            lease_id: "lease-1".into(),
            run_id: "run-1".into(),
            workspace_path: PathBuf::from("/tmp/ws"),
            forwarder_binary: PathBuf::from("/tmp/boss-event"),
        };
        let interception = interception_config(|c| {
            c.data_dir = Some(PathBuf::from("/tmp/boss-data"));
            c.path_guard_script = Some(PathBuf::from("/tmp/settings/boss-path-guard.py"));
            // Isolate to exactly path guard + boss-launch guard for this test.
            c.is_standard_worker = false;
        });

        let written = write_hooks(&grok_home, &obs_config, &interception, false).unwrap();
        assert_eq!(written.len(), 2);

        let adapter_path = grok_home.join("hooks").join(ADAPTER_FILENAME);
        assert!(adapter_path.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&adapter_path).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "adapter must be executable");
        }

        let hooks_path = hooks_file_path(&grok_home);
        let hooks_doc: serde_json::Value = serde_json::from_str(&fs::read_to_string(&hooks_path).unwrap()).unwrap();
        let pre_tool_use = hooks_doc["hooks"]["PreToolUse"].as_array().unwrap();
        // forwarder + path guard + boss-launch guard + github-repo-admin guard.
        assert_eq!(pre_tool_use.len(), 4, "{pre_tool_use:#?}");
        let forwarder_command = pre_tool_use[0]["hooks"][0]["command"].as_str().unwrap();
        assert!(forwarder_command.contains("/tmp/boss-event"));
        assert_eq!(
            pre_tool_use[0]["hooks"][0]["timeout"].as_u64(),
            Some(FORWARDER_HOOK_TIMEOUT_SEC),
            "on-disk PreToolUse forwarder must carry the short timeout"
        );
        // Stop is the freeze-critical event: its omitted-timeout default is 600s.
        assert_eq!(
            hooks_doc["hooks"]["Stop"][0]["hooks"][0]["timeout"].as_u64(),
            Some(FORWARDER_HOOK_TIMEOUT_SEC),
            "on-disk Stop forwarder must not inherit Grok's 600s stop-gate default"
        );
        let guard_1 = pre_tool_use[1]["hooks"][0]["command"].as_str().unwrap();
        assert!(guard_1.starts_with(&shell_quote(&adapter_path.display().to_string())));
        assert!(guard_1.contains("BOSS_DATA_DIR="));
        assert!(
            guard_1.contains("PostToolUseFailure"),
            "a denied guard must still close its open call: {guard_1}"
        );
        let guard_2 = pre_tool_use[2]["hooks"][0]["command"].as_str().unwrap();
        assert!(guard_2.contains("python3 -c"));
        for event in ["PostToolUseFailure", "PermissionDenied"] {
            assert!(
                hooks_doc["hooks"][event].as_array().is_some_and(|a| !a.is_empty()),
                "missing forwarder wiring for {event}: {hooks_doc:#}"
            );
        }
    }

    #[test]
    fn write_hooks_gives_checkleft_a_two_hour_timeout() {
        let tmp = tempfile::TempDir::new().unwrap();
        let grok_home = tmp.path().join("grok-home");
        fs::create_dir_all(&grok_home).unwrap();
        let obs_config = ProgressObservationConfig {
            events_socket_path: PathBuf::from("/tmp/events.sock"),
            lease_id: "lease-1".into(),
            run_id: "run-1".into(),
            workspace_path: PathBuf::from("/tmp/ws"),
            forwarder_binary: PathBuf::from("/tmp/boss-event"),
        };
        let interception = interception_config(|c| {
            c.checkleft_guard_script = Some(PathBuf::from("/tmp/settings/boss-checkleft-push-guard.py"));
        });
        write_hooks(&grok_home, &obs_config, &interception, false).unwrap();
        let hooks_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(hooks_file_path(&grok_home)).unwrap()).unwrap();
        let pre_tool_use = hooks_doc["hooks"]["PreToolUse"].as_array().unwrap();
        let checkleft = pre_tool_use
            .iter()
            .find(|entry| {
                entry["hooks"][0]["command"]
                    .as_str()
                    .is_some_and(|c| c.contains("boss-checkleft-push-guard.py"))
            })
            .expect("standard worker must arm the checkleft push guard");
        assert_eq!(
            checkleft["hooks"][0]["timeout"].as_u64(),
            Some(crate::CHECKLEFT_GUARD_HOOK_TIMEOUT_SECS),
            "Grok must not cut the checkleft gate at a short default: {checkleft}"
        );
    }

    fn python3_available() -> bool {
        std::process::Command::new("python3")
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Run the real adapter script end to end against a stub guard, the way
    /// Grok itself would invoke it: `<adapter> <guard-command>` with a raw
    /// (camelCase) Grok payload on stdin.
    fn run_adapter(
        adapter_path: &Path,
        guard_command: &str,
        grok_payload: &serde_json::Value,
        real_hook_env: bool,
    ) -> (i32, String, String) {
        let mut cmd = std::process::Command::new("python3");
        cmd.arg(adapter_path).arg(guard_command);
        for key in [
            "GROK_HOOK_EVENT",
            "GROK_HOOK_NAME",
            "GROK_SESSION_ID",
            "GROK_WORKSPACE_ROOT",
            "CLAUDE_PROJECT_DIR",
            "GROK_AGENT",
        ] {
            cmd.env_remove(key);
        }
        if real_hook_env {
            // This fixture was recorded from the installed Grok 0.2.114 hook
            // runner. Loading it keeps this acceptance path tied to the
            // runner's contract rather than manufacturing one in the test.
            let hook_env: std::collections::BTreeMap<String, String> =
                serde_json::from_str(include_str!("testdata/grok-hook-env-0.2.114.json"))
                    .expect("real Grok hook environment fixture must be valid JSON");
            cmd.envs(hook_env);
        }
        cmd.stdin(std::process::Stdio::piped());
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().expect("spawn python3 adapter");
        {
            use std::io::Write;
            child
                .stdin
                .as_mut()
                .unwrap()
                .write_all(grok_payload.to_string().as_bytes())
                .unwrap();
        }
        let output = child.wait_with_output().expect("wait adapter");
        (
            output.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&output.stdout).into_owned(),
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }

    /// The variable-program guard, end to end through the adapter with raw
    /// Grok payloads: the taught `"$BOSS_BIN"` spellings are refused with the
    /// spelling to use instead, and everything else is left to the
    /// permission rules.
    #[test]
    fn variable_boss_program_guard_redirects_to_the_bare_spelling_only() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());
        let decide = |command: serde_json::Value| -> serde_json::Value {
            let payload = json!({
                "hookEventName": "pre_tool_use",
                "toolName": "run_terminal_command",
                "toolInput": {"command": command},
            });
            let (code, stdout, stderr) =
                run_adapter(&adapter_path, VARIABLE_BOSS_PROGRAM_GUARD_COMMAND, &payload, true);
            assert_eq!(code, 0, "stdout={stdout} stderr={stderr}");
            serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("{error}: {stdout} {stderr}"))
        };

        for command in [
            "boss propose effort-escalation --level large --reason 'x'; true",
            "boss propose effort-escalation --level large --reason 'x' --run-id other",
            "boss propose effort-escalation --level large --reason \"$(id)\"",
        ] {
            assert_eq!(decide(json!(command))["decision"], "deny");
        }
        assert_eq!(
            decide(json!(
                "boss propose effort-escalation --level large --reason 'needs more analysis'"
            ))["decision"],
            "allow"
        );

        for refused in [
            "\"$BOSS_BIN\" task show abc",
            "$BOSS_BIN propose done --outcome delivered --summary ok",
            "${BOSS_BIN} pr status --json",
            "echo \"BOSS_BIN=$BOSS_BIN\"; \"$BOSS_BIN\" --help 2>&1 | head -80",
        ] {
            let decision = decide(json!(refused));
            assert_eq!(decision["decision"], "deny", "{refused}: {decision}");
            let reason = decision["reason"].as_str().unwrap_or_default();
            assert!(
                reason.contains("literal word boss in place of every $BOSS_BIN"),
                "{refused}: the refusal must name the spelling to use: {reason}"
            );
            assert!(
                reason.contains("contains $BOSS_BIN or ${BOSS_BIN}"),
                "{refused}: the refusal must describe what the guard matches: {reason}"
            );
        }
        for passed in [
            "boss task show abc",
            "boss propose done --outcome delivered --summary \"all good\"",
            "gh pr view 12 --json state",
            // A different variable is the permission rules' business.
            "ls \"$BOSS_BIN_DIR\"",
            "uname -a",
        ] {
            assert_eq!(decide(json!(passed)), json!({"decision": "allow"}), "{passed}");
        }
        // A payload this guard cannot read is not judged here.
        assert_eq!(decide(json!(["not", "a", "string"])), json!({"decision": "allow"}));
    }

    #[test]
    fn write_hooks_arms_the_variable_program_guard_only_for_deny_by_default_kinds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let obs_config = ProgressObservationConfig {
            events_socket_path: PathBuf::from("/tmp/events.sock"),
            lease_id: "lease-1".into(),
            run_id: "run-1".into(),
            workspace_path: PathBuf::from("/tmp/ws"),
            forwarder_binary: PathBuf::from("/tmp/boss-event"),
        };
        let interception = interception_config(|c| c.is_standard_worker = false);
        let guard_count = |deny_by_default: bool| {
            let grok_home = tmp.path().join(format!("grok-home-{deny_by_default}"));
            fs::create_dir_all(&grok_home).unwrap();
            write_hooks(&grok_home, &obs_config, &interception, deny_by_default).unwrap();
            let hooks_doc: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(hooks_file_path(&grok_home)).unwrap()).unwrap();
            hooks_doc["hooks"]["PreToolUse"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|entry| {
                    entry["hooks"][0]["command"]
                        .as_str()
                        .is_some_and(|command| command.contains("in place of"))
                })
                .map(|entry| entry["matcher"].as_str().unwrap_or_default().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(guard_count(true), vec!["Bash".to_owned()]);
        assert!(guard_count(false).is_empty());

        let grok_home = tmp.path().join("grok-home-deny-launch-guard");
        fs::create_dir_all(&grok_home).unwrap();
        write_hooks(&grok_home, &obs_config, &interception, true).unwrap();
        let hooks_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(hooks_file_path(&grok_home)).unwrap()).unwrap();
        let commands: Vec<&str> = hooks_doc["hooks"]["PreToolUse"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|entry| entry["hooks"][0]["command"].as_str())
            .collect();
        assert!(
            commands
                .iter()
                .all(|command| !command.contains("PROD='/tmp/boss-engine.sock'")),
            "deny-by-default Grok must drop the launch guard so taught `boss` is admitted: {commands:?}"
        );
    }

    fn write_adapter_script(dir: &Path) -> PathBuf {
        let path = dir.join(ADAPTER_FILENAME);
        write_executable(&path, GROK_HOOK_ADAPTER_SCRIPT).unwrap();
        path
    }

    /// Acceptance (design T-09): a fixture worker attempting `gh pr create`
    /// through a raw Grok `run_terminal_command` payload is demonstrably
    /// refused via the unmodified PR-redirect guard, not silently approved.
    #[test]
    fn pr_redirect_guard_denies_gh_pr_create_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "sessionId": "s-1",
            "cwd": "/tmp/ws",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "gh pr create --title x --body y"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, PR_REDIRECT_GUARD_COMMAND, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(decision["decision"], "deny", "gh pr create must be refused: {stdout}");
        assert!(
            decision["reason"].as_str().unwrap().contains("CUBE_BIN"),
            "reason must redirect to $CUBE_BIN: {stdout}"
        );
    }

    /// Same guard, `jj git push` — the other bare-VCS-push phrasing the
    /// design calls out by name.
    #[test]
    fn pr_redirect_guard_denies_jj_git_push_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "jj git push --branch my-feature"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, PR_REDIRECT_GUARD_COMMAND, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(decision["decision"], "deny", "jj git push must be refused: {stdout}");
    }

    /// A benign shell command through the same guard must be allowed —
    /// otherwise the negative tests above would be meaningless (a guard
    /// that denies everything "passes" them too).
    #[test]
    fn pr_redirect_guard_allows_benign_command_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "echo hello"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, PR_REDIRECT_GUARD_COMMAND, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "allow",
            "benign command must be allowed: {stdout}"
        );
    }

    /// Acceptance: a reviewer's build-command guard (shared unchanged with
    /// Claude and Codex — see [`REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND`])
    /// through Grok's own adapter/translation layer, the way a Grok reviewer
    /// session would actually see it. This executes the script through the
    /// adapter to confirm a build command is actually denied for Grok —
    /// `reviewer_gets_the_shared_static_analysis_guard` only checks that the
    /// guard is wired into `guard_commands`'s output and does not execute
    /// it — the way the `pr_redirect_guard_*_via_grok_payload` tests above
    /// do for the PR-redirect guard.
    #[test]
    fn reviewer_static_analysis_guard_denies_a_build_command_via_grok_payload() {
        assert!(
            python3_available(),
            "python3 is required for the reviewer guard acceptance test"
        );
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "cargo test --workspace"},
        });

        let (code, stdout, _stderr) =
            run_adapter(&adapter_path, REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "deny",
            "reviewer must not be able to run a build/test command: {stdout}"
        );

        let benign_payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "jj diff --stat"},
        });
        let (code, stdout, _stderr) = run_adapter(
            &adapter_path,
            REVIEWER_STATIC_ANALYSIS_GUARD_COMMAND,
            &benign_payload,
            true,
        );
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "allow",
            "reviewer must still be able to run a read-only command: {stdout}"
        );
    }

    /// Revision-PR guard: a revision worker attempting `gh pr create` (via
    /// the `write` tool spelling too, to prove the tool-name map is applied
    /// even off the Bash matcher) is refused.
    #[test]
    fn revision_pr_guard_denies_gh_pr_create_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "gh pr create --title x --body y"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, REVISION_PR_GUARD_COMMAND, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "deny",
            "revision worker must not open a new PR: {stdout}"
        );
    }

    /// Boss-launch guard: attempting to run the installed Boss.app is
    /// refused via a Grok `run_terminal_command` payload.
    #[test]
    fn boss_launch_guard_denies_open_boss_app_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        for command in [
            "open -a Boss",
            "open -a Boss # it's installed",
            "# don't restart\n\"$BOSS_BIN\" engine stop",
            "echo 'unterminated\nopen -a Boss",
        ] {
            let payload = json!({
                "hookEventName": "pre_tool_use",
                "toolName": "run_terminal_command",
                "toolInput": {"command": command},
            });

            let (code, stdout, _stderr) = run_adapter(&adapter_path, BOSS_LAUNCH_GUARD_COMMAND, &payload, true);
            assert_eq!(code, 0);
            let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
            assert_eq!(decision["decision"], "deny", "must refuse to launch Boss.app: {stdout}");
        }
    }

    #[test]
    fn standard_launch_guard_admits_reordered_and_idempotency_key_effort_forms() {
        use std::io::Write as _;
        use std::process::{Command, Stdio};
        let decide = |command: &str| -> serde_json::Value {
            let mut child = Command::new("sh")
                .arg("-c")
                .arg(BOSS_LAUNCH_GUARD_COMMAND)
                .env("BOSS_BIN", "/usr/bin/true")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("start launch guard");
            let payload = serde_json::json!({"tool_input": {"command": command}}).to_string();
            child
                .stdin
                .as_mut()
                .expect("guard stdin")
                .write_all(payload.as_bytes())
                .expect("write hook payload");
            let output = child.wait_with_output().expect("wait for launch guard");
            assert!(output.status.success(), "guard process failed: {output:?}");
            serde_json::from_slice(&output.stdout).expect("guard decision JSON")
        };
        for command in [
            r#""$BOSS_BIN" propose effort-escalation --reason "needs more analysis" --level large"#,
            r#""$BOSS_BIN" propose effort-escalation --level large --reason "needs more analysis" --idempotency-key k"#,
        ] {
            assert_eq!(decide(command)["decision"], "approve", "{command}");
        }
    }

    #[test]
    fn ci_watch_guard_blocks_native_grok_command_payload() {
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter = write_adapter_script(tmp.path());
        let guards = guard_commands(&interception_config(|c| c.is_standard_worker = true));
        let guard = guards
            .iter()
            .find(|guard| guard.command.contains("polls GitHub for CI"))
            .unwrap();
        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "gh pr checks --watch"},
        });
        let (code, stdout, stderr) = run_adapter(&adapter, &guard.command, &payload, true);
        assert_eq!(code, 0, "{stderr}");
        let decision: serde_json::Value = serde_json::from_str(&stdout).unwrap();
        assert_eq!(decision["decision"], "deny");
        assert!(stdout.contains("pr checks --wait"));
    }

    #[test]
    fn grok_adapter_translates_signal_guard_block_and_allow() {
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());
        let guards = guard_commands(&interception_config(|c| c.is_standard_worker = false));
        let body = guards[0]
            .command
            .strip_prefix("python3 -c \"")
            .and_then(|rest| rest.strip_suffix('"'))
            .expect("launch guard is python3 -c");
        let script = tmp.path().join("signal_guard.py");
        std::fs::write(&script, body).unwrap();
        let guard = format!("python3 {}", script.display());
        for (command, expected) in [("pkill foo", "deny"), ("pgrep -f foo", "allow")] {
            let payload = json!({
                "hookEventName": "pre_tool_use",
                "toolName": "run_terminal_command",
                "toolInput": {"command": command},
            });
            let (code, stdout, stderr) = run_adapter(&adapter_path, &guard, &payload, true);
            assert_eq!(code, 0, "{command}: {stderr}");
            let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
            assert_eq!(decision["decision"], expected, "{command}: {stdout}");
        }
    }

    /// Path guard: a `write` tool call targeting a path under the Boss data
    /// dir is refused. Exercises the `write` -> `Write` tool-name rename and
    /// the guard's `file_path` check via a native (non-Bash) Grok tool.
    #[test]
    fn path_guard_denies_write_under_boss_data_dir_via_grok_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());
        let data_dir = tmp.path().join("boss-data");
        fs::create_dir_all(&data_dir).unwrap();
        let guard_script = write_path_guard_script(tmp.path());

        let guard_command = format!(
            "BOSS_DATA_DIR={} python3 {}",
            shell_quote(&data_dir.display().to_string()),
            shell_quote(&guard_script.display().to_string()),
        );

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "write",
            "cwd": tmp.path().display().to_string(),
            "toolInput": {"file_path": data_dir.join("state.db").display().to_string(), "content": "x"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, &guard_command, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "deny",
            "write under the Boss data dir must be refused: {stdout}"
        );
    }

    /// Fail-closed: missing runner-injected Grok hook identity must deny, never
    /// silently approve or pass the payload through unmodified.
    #[test]
    fn adapter_fails_closed_without_grok_hook_identity() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "echo hello"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, PR_REDIRECT_GUARD_COMMAND, &payload, false);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "deny",
            "missing Grok hook identity must fail closed: {stdout}"
        );
    }

    /// Fail-closed: a malformed (non-JSON) stdin payload must deny.
    #[test]
    fn adapter_fails_closed_on_malformed_payload() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let mut cmd = std::process::Command::new("python3");
        cmd.arg(&adapter_path)
            .arg(PR_REDIRECT_GUARD_COMMAND)
            .env("GROK_HOOK_EVENT", "pre_tool_use")
            .env("GROK_HOOK_NAME", "global/boss-provision:pre_tool_use[0].hooks[0]")
            .env("GROK_SESSION_ID", "test-session")
            .env("GROK_WORKSPACE_ROOT", "/tmp/ws")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        {
            use std::io::Write;
            child.stdin.as_mut().unwrap().write_all(b"not json at all").unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "deny",
            "malformed payload must fail closed: {stdout}"
        );
    }

    /// Fail-closed: a guard that emits an unrecognised decision string
    /// (not block/approve/deny/allow) must deny, not silently approve.
    #[test]
    fn adapter_fails_closed_on_unrecognised_guard_decision() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());

        let weird_guard = r#"python3 -c "import json; print(json.dumps({'decision':'permit'}))""#;
        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "echo hello"},
        });

        let (code, stdout, _stderr) = run_adapter(&adapter_path, weird_guard, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(
            decision["decision"], "deny",
            "unrecognised guard decision must fail closed: {stdout}"
        );
    }

    /// A guard's own `deny`/`allow` output (Grok-native vocabulary, not
    /// emitted by Boss's five guards today) passes through unchanged.
    #[test]
    fn adapter_passes_through_native_deny_and_allow() {
        if !python3_available() {
            eprintln!("python3 not available; skipping adapter acceptance test");
            return;
        }
        let tmp = tempfile::TempDir::new().unwrap();
        let adapter_path = write_adapter_script(tmp.path());
        let payload = json!({
            "hookEventName": "pre_tool_use",
            "toolName": "run_terminal_command",
            "toolInput": {"command": "echo hello"},
        });

        let deny_guard = r#"python3 -c "import json; print(json.dumps({'decision':'deny','reason':'native deny'}))""#;
        let (code, stdout, _stderr) = run_adapter(&adapter_path, deny_guard, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(decision["decision"], "deny");
        assert_eq!(decision["reason"], "native deny");

        let allow_guard = r#"python3 -c "import json; print(json.dumps({'decision':'allow'}))""#;
        let (code, stdout, _stderr) = run_adapter(&adapter_path, allow_guard, &payload, true);
        assert_eq!(code, 0);
        let decision: serde_json::Value = serde_json::from_str(&stdout).expect(&stdout);
        assert_eq!(decision["decision"], "allow");
    }

    /// Minimal standalone copy of the path guard's canonical-prefix logic is
    /// unnecessary — reuse the exact script content the design cites
    /// (`core/src/worker_setup.rs` `PATH_GUARD_SCRIPT`) so this test proves
    /// the *real* guard blocks, not a stand-in. `core` is a higher-level
    /// crate this one must not depend on, so the script body is duplicated
    /// verbatim here for the test fixture only (never used at runtime: the
    /// engine always supplies the real materialised path via
    /// `PermissionInput::path_guard_script`).
    fn write_path_guard_script(dir: &Path) -> PathBuf {
        let path = dir.join("boss-path-guard.py");
        write_executable(&path, PATH_GUARD_SCRIPT_FIXTURE).unwrap();
        path
    }

    const PATH_GUARD_SCRIPT_FIXTURE: &str = r#"#!/usr/bin/env python3
import json
import os
import shlex
import sys


def canonical(path, cwd):
    expanded = os.path.expanduser(os.path.expandvars(path))
    if not os.path.isabs(expanded):
        expanded = os.path.join(cwd, expanded)
    return os.path.realpath(expanded)


def is_inside(child, parent):
    parent = parent.rstrip(os.sep)
    if not parent:
        return False
    return child == parent or child.startswith(parent + os.sep)


def emit(decision, reason=None):
    out = {"decision": decision}
    if reason is not None:
        out["reason"] = reason
    sys.stdout.write(json.dumps(out))
    sys.exit(0)


def main():
    raw_dir = os.environ.get("BOSS_DATA_DIR", "").strip()
    if not raw_dir:
        emit("approve")
    data_dir = os.path.realpath(os.path.expanduser(raw_dir))

    try:
        payload = json.load(sys.stdin)
    except Exception:
        emit("approve")
    if not isinstance(payload, dict):
        emit("approve")

    tool = payload.get("tool_name") or ""
    tool_input = payload.get("tool_input")
    if not isinstance(tool_input, dict):
        tool_input = {}
    cwd = payload.get("cwd") or os.getcwd()

    candidates = []
    for key in ("file_path", "notebook_path", "path"):
        value = tool_input.get(key)
        if isinstance(value, str) and value:
            candidates.append(value)

    if tool == "Bash":
        command = tool_input.get("command")
        if isinstance(command, str):
            try:
                tokens = shlex.split(command)
            except Exception:
                tokens = command.split()
            candidates.extend(tokens)

    for candidate in candidates:
        try:
            if is_inside(canonical(candidate, cwd), data_dir):
                emit("block", "blocked: inside boss data dir")
        except Exception:
            continue

    emit("approve")


if __name__ == "__main__":
    main()
"#;
}
