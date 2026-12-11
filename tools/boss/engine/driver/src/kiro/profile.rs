//! Kiro agent profile (`agents/boss-worker.json`) and CLI settings (`settings/cli.json`)
//! rendering and strict validation.
//!
//! Two profile postures are rendered and validated:
//! 1. **Unconfigured provisioning posture** ([`render_agent_profile`], written by
//!    `provision_workspace` before `write_permission_config`): all eighteen Kiro
//!    3.8.1 capabilities set `effect: "deny"`, `tools: []`, `excludedTools`
//!    omitted, MCP and Powers disabled, and the four lifecycle hooks installed.
//! 2. **Mediated approval posture** ([`render_mediated_agent_profile`], written by
//!    `write_permission_config`): the fifteen concrete leaf capabilities are
//!    listed explicitly — `effect: "ask"` on the file capabilities
//!    (`fs_read`, `fs_write`), `allow` on shell after the mandatory Boss
//!    `PreToolUse` check, and `effect: "deny"` on the remaining
//!    twelve concrete capabilities — because KAS 0.66.145 compiles umbrella
//!    meta-capabilities (`all`, `builtin`, `filesystem`) to Cedar `forbid`
//!    statements that override `ask`. Only the nine qualified tools are exposed,
//!    interactive background process and context-disclosure helpers are excluded,
//!    `boss-PermissionRequest` mediates every `ask` capability with a 30 s hook
//!    timeout, and any `PreToolUse` hook able to allow early is refused as a
//!    configuration integrity mismatch.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use boss_ssh_transport::shell_quote;
use serde::{Deserialize, Serialize};

use crate::WorkerKind;

/// Agent profile name passed via `--agent boss-worker` and checked in `session.json`.
pub const AGENT_PROFILE_NAME: &str = "boss-worker";

/// Default qualified model used in the base profile before spawn-time `--model` selection.
pub const DEFAULT_PROFILE_MODEL: &str = "claude-sonnet-5.5";

/// Hook timeout (seconds) placed on top-level lifecycle / `PostToolUse` hook objects.
pub const KIRO_LIFECYCLE_HOOK_TIMEOUT_SECS: u64 = 15;

/// Fixed `PermissionRequest` hook timeout (seconds) recorded from two-session
/// concurrent production-adapter qualification (`77.0`–`625.0` ms end-to-end
/// turnaround, `165.0` ms median through `kiro-permission-adapter.py`,
/// `boss-event`, all three shared guard scripts, and attested session binding, plus headroom above `boss-event`'s
/// 12 s socket connect-retry budget).
pub const KIRO_PERMISSION_HOOK_TIMEOUT_SECS: u64 = 30;

/// Adapter-owned deadline for the entire shell authorization chain.
pub const KIRO_SHELL_GUARD_DEADLINE_SECS: u64 = 30;

/// Mandatory deny-only shell guard hook name shared by both integrity validators.
pub const SHELL_PRE_TOOL_USE_HOOK_NAME: &str = "boss-PreToolUse-shell";

/// Argument that makes the permission adapter deny-only on `PreToolUse`.
pub const SHELL_PRE_TOOL_USE_DENY_ONLY_ARG: &str = "--pre-tool-use-deny-only";

/// Shell suffix that converts every ordinary hook failure into Kiro's blocking
/// exit code. Kiro treats other non-zero hook exits as informational.
pub const SHELL_PRE_TOOL_USE_EXIT_SUFFIX: &str = "|| exit 2";

/// Python assignments shared with the adapter and standalone integrity verifier.
pub fn render_shell_guard_constants_py() -> String {
    let matcher = shell_pre_tool_use_matcher();
    let command_suffix = format!(" {SHELL_PRE_TOOL_USE_DENY_ONLY_ARG} {SHELL_PRE_TOOL_USE_EXIT_SUFFIX}");
    format!(
        "SHELL_PRE_TOOL_USE_HOOK_NAME = {SHELL_PRE_TOOL_USE_HOOK_NAME:?}\n\
         SHELL_PRE_TOOL_USE_MATCHER = {matcher:?}\n\
         SHELL_PRE_TOOL_USE_COMMAND_SUFFIX = {command_suffix:?}\n\
         KIRO_SHELL_GUARD_DEADLINE_SECS = {KIRO_SHELL_GUARD_DEADLINE_SECS}\n"
    )
}

/// The adapter owns the deadline and exits 2 on failure. Kiro treats its own
/// hook timeout as informational, so the hook object uses `timeout: 0` and
/// this suffix translates ordinary failures into Kiro's blocking exit code.
pub fn shell_pre_tool_use_command(permission_command: &str) -> String {
    format!("{permission_command} {SHELL_PRE_TOOL_USE_DENY_ONLY_ARG} {SHELL_PRE_TOOL_USE_EXIT_SUFFIX}")
}

/// Fixed unanswered-approval deadline (seconds) after which an unresolved
/// `pending_interaction` (`tool_approval`) is treated as a permission-relay
/// failure. Strictly exceeds [`KIRO_PERMISSION_HOOK_TIMEOUT_SECS`].
pub const KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS: u64 = 45;

const _: () = assert!(KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS > KIRO_PERMISSION_HOOK_TIMEOUT_SECS);

/// Verified `<KIRO_HOME>/settings/cli.json` content that disables background auto-updates.
pub const CLI_SETTINGS_JSON: &str = "{\n  \"app.disableAutoupdates\": true\n}\n";

/// Complete 18-capability vocabulary in Kiro CLI 3.8.1 / KAS 0.66.145 (`all` excludes `sandbox_network`).
pub const ALL_KIRO_CAPABILITIES: [&str; 18] = [
    "all",
    "builtin",
    "filesystem",
    "fs_read",
    "fs_write",
    "shell",
    "web_fetch",
    "web_search",
    "mcp",
    "subagent",
    "skill",
    "power",
    "context",
    "diagnostics",
    "workflow",
    "sessions",
    "code_review",
    "sandbox_network",
];

/// Aggregate Cedar meta-capabilities in KAS 0.66.145 (`isMetaCapability == true`).
pub const UMBRELLA_KIRO_CAPABILITIES: [&str; 3] = ["all", "builtin", "filesystem"];

/// Concrete leaf capabilities mediated by the Boss authorization adapter.
pub const QUALIFIED_KIRO_CAPABILITIES: [&str; 3] = ["fs_read", "fs_write", "shell"];

/// Concrete leaf capabilities kept unconditionally `effect: "deny"` in v1.
pub const DENIED_LEAF_KIRO_CAPABILITIES: [&str; 12] = [
    "web_fetch",
    "web_search",
    "mcp",
    "subagent",
    "skill",
    "power",
    "context",
    "diagnostics",
    "workflow",
    "sessions",
    "code_review",
    "sandbox_network",
];

/// Single source of truth for the exact 9 qualified tools on Kiro CLI 3.8.1 / KAS 0.66.145:
/// `(native_tool_name, kiro_capability, canonical_boss_tool_name)`.
pub const QUALIFIED_KIRO_TOOL_SPECS: [(&str, &str, &str); 9] = [
    ("read_file", "fs_read", "Read"),
    ("list_directory", "fs_read", "Glob"),
    ("file_search", "fs_read", "Glob"),
    ("grep_search", "fs_read", "Grep"),
    ("fs_write", "fs_write", "Write"),
    ("str_replace", "fs_write", "Edit"),
    ("fs_append", "fs_write", "Edit"),
    ("delete_file", "fs_write", "Write"),
    ("execute_bash", "shell", "Bash"),
];

/// Native shell tool, looked up from [`QUALIFIED_KIRO_TOOL_SPECS`] so the
/// mandatory guard matcher cannot drift from the qualified shell tool.
pub fn shell_tool_name() -> &'static str {
    QUALIFIED_KIRO_TOOL_SPECS
        .iter()
        .find(|(_, capability, _)| *capability == "shell")
        .map(|(tool, _, _)| *tool)
        .expect("QUALIFIED_KIRO_TOOL_SPECS must include the shell tool")
}

/// Exact PreToolUse matcher for the native shell tool.
pub fn shell_pre_tool_use_matcher() -> String {
    format!("^{}$", shell_tool_name())
}

/// Exact 9 tools qualified across `fs_read` (4), `fs_write` (4), and `shell` (1).
pub const QUALIFIED_KIRO_TOOLS: [&str; 9] = [
    QUALIFIED_KIRO_TOOL_SPECS[0].0,
    QUALIFIED_KIRO_TOOL_SPECS[1].0,
    QUALIFIED_KIRO_TOOL_SPECS[2].0,
    QUALIFIED_KIRO_TOOL_SPECS[3].0,
    QUALIFIED_KIRO_TOOL_SPECS[4].0,
    QUALIFIED_KIRO_TOOL_SPECS[5].0,
    QUALIFIED_KIRO_TOOL_SPECS[6].0,
    QUALIFIED_KIRO_TOOL_SPECS[7].0,
    QUALIFIED_KIRO_TOOL_SPECS[8].0,
];

/// Map a native Kiro tool name to its canonical Boss tool name from [`QUALIFIED_KIRO_TOOL_SPECS`].
pub fn canonical_kiro_tool_name(native: &str) -> &str {
    QUALIFIED_KIRO_TOOL_SPECS
        .iter()
        .find_map(|&(name, _cap, canonical)| (name == native).then_some(canonical))
        .unwrap_or(native)
}

/// Render `KNOWN_TOOLS` Python dict from [`QUALIFIED_KIRO_TOOL_SPECS`] so Rust and
/// `kiro/adapter.py` cannot drift.
pub fn render_kiro_known_tools_py() -> String {
    let mut out = String::from("KNOWN_TOOLS = {\n");
    for (native, cap, canonical) in QUALIFIED_KIRO_TOOL_SPECS {
        out.push_str(&format!("    {native:?}: ({cap:?}, {canonical:?}),\n"));
    }
    out.push('}');
    out
}

/// Auto-injected or interactive tools explicitly excluded from the mediated profile.
pub const EXCLUDED_KIRO_TOOLS: [&str; 8] = [
    "disclose_context",
    "job_list",
    "job_cancel",
    "control_bash_process",
    "control_pwsh_process",
    "control_process",
    "list_processes",
    "get_process_output",
];

/// Lifecycle events wired on the base Kiro worker profile.
pub const KIRO_LIFECYCLE_EVENTS: [&str; 4] = ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd"];

/// Recorded worker-kind posture stored in the integrity manifest alongside the profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiroWorkerPosture {
    pub worker_kind: String,
    pub forced_permission_mode: Option<String>,
    pub forbids_writes: bool,
    pub allowlist_only: bool,
}

impl KiroWorkerPosture {
    pub fn for_kind(kind: WorkerKind) -> Self {
        let forced = crate::capability_rules::forced_permission_mode(kind).map(str::to_owned);
        let forbids_writes = !matches!(kind, WorkerKind::Standard);
        let allowlist_only = forced.is_some();
        let name = match kind {
            WorkerKind::Standard => "standard",
            WorkerKind::Reviewer => "reviewer",
            WorkerKind::Triage => "triage",
            WorkerKind::AnswerAgent => "answer_agent",
            WorkerKind::ReviewGuide => "review_guide",
            WorkerKind::Progression => "progression",
        };
        Self {
            worker_kind: name.to_owned(),
            forced_permission_mode: forced,
            forbids_writes,
            allowlist_only,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KiroAgentProfile {
    pub name: String,
    pub description: String,
    pub model: String,
    #[builder(default)]
    pub tools: Vec<String>,
    #[builder(default)]
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_tools: Vec<String>,
    #[builder(default)]
    pub include_mcp_json: bool,
    #[builder(default)]
    pub include_powers: bool,
    #[builder(default)]
    pub resources: Vec<String>,
    pub permissions: KiroPermissionsBlock,
    pub hooks: Vec<KiroHookEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KiroPermissionsBlock {
    pub rules: Vec<KiroPermissionRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KiroPermissionRule {
    pub capability: String,
    pub effect: String,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "match")]
    pub match_cond: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KiroHookEntry {
    pub name: String,
    pub trigger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    pub timeout: u64,
    pub action: KiroHookAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KiroHookAction {
    #[serde(rename = "type")]
    pub action_type: String,
    pub command: String,
}

fn build_lifecycle_hooks(hook_script_path: &Path, include_post_tool_use: bool) -> Vec<KiroHookEntry> {
    let quoted_script = shell_quote(&hook_script_path.display().to_string());
    let mut events: Vec<&str> = KIRO_LIFECYCLE_EVENTS.to_vec();
    if include_post_tool_use {
        events.push("PostToolUse");
    }
    events
        .into_iter()
        .map(|event| KiroHookEntry {
            name: format!("boss-{event}"),
            trigger: event.to_owned(),
            matcher: None,
            timeout: KIRO_LIFECYCLE_HOOK_TIMEOUT_SECS,
            action: KiroHookAction {
                action_type: "command".to_owned(),
                command: format!("python3 -I {quoted_script} {event}"),
            },
        })
        .collect()
}

/// Build the initial unconfigured 18-deny Kiro agent profile before `write_permission_config`.
pub fn render_agent_profile(hook_script_path: &Path, model: &str) -> anyhow::Result<KiroAgentProfile> {
    if !hook_script_path.is_absolute() {
        bail!(
            "kiro hook script path must be absolute, got {}",
            hook_script_path.display()
        );
    }
    let rules = ALL_KIRO_CAPABILITIES
        .iter()
        .map(|cap| KiroPermissionRule {
            capability: (*cap).to_owned(),
            effect: "deny".to_owned(),
            match_cond: None,
            exclude: None,
        })
        .collect();

    let hooks = build_lifecycle_hooks(hook_script_path, false);

    let profile = KiroAgentProfile::builder()
        .name(AGENT_PROFILE_NAME)
        .description("Boss managed Kiro worker profile")
        .model(model)
        .permissions(KiroPermissionsBlock { rules })
        .hooks(hooks)
        .build();
    validate_agent_profile_with_permission(&profile, Some(hook_script_path), None)?;
    Ok(profile)
}

pub fn render_agent_profile_json(hook_script_path: &Path, model: &str) -> anyhow::Result<String> {
    let profile = render_agent_profile(hook_script_path, model)?;
    Ok(serde_json::to_string_pretty(&profile).context("serializing Kiro agent profile")? + "\n")
}

/// Build the mediated Kiro agent profile exposing only the nine qualified tools.
/// File capabilities use native `ask` answered by `boss-PermissionRequest`.
/// Shell uses native `allow`, valid only together with the mandatory deny-only
/// `boss-PreToolUse-shell` guard, because Kiro's shell evaluator can turn a
/// PermissionRequest allow into a human-required ask.
pub fn render_mediated_agent_profile(
    hook_script_path: &Path,
    permission_command: &str,
    model: &str,
) -> anyhow::Result<KiroAgentProfile> {
    if !hook_script_path.is_absolute() {
        bail!(
            "kiro hook script path must be absolute, got {}",
            hook_script_path.display()
        );
    }
    if permission_command.trim().is_empty() {
        bail!("kiro permission hook command must not be empty");
    }

    let mut rules = Vec::with_capacity(QUALIFIED_KIRO_CAPABILITIES.len() + DENIED_LEAF_KIRO_CAPABILITIES.len());
    for cap in QUALIFIED_KIRO_CAPABILITIES {
        rules.push(KiroPermissionRule {
            capability: cap.to_owned(),
            effect: if cap == "shell" { "allow" } else { "ask" }.to_owned(),
            match_cond: None,
            exclude: None,
        });
    }
    for cap in DENIED_LEAF_KIRO_CAPABILITIES {
        rules.push(KiroPermissionRule {
            capability: cap.to_owned(),
            effect: "deny".to_owned(),
            match_cond: None,
            exclude: None,
        });
    }

    let mut hooks = build_lifecycle_hooks(hook_script_path, true);
    hooks.push(KiroHookEntry {
        name: "boss-PermissionRequest".to_owned(),
        trigger: "PermissionRequest".to_owned(),
        matcher: None,
        timeout: KIRO_PERMISSION_HOOK_TIMEOUT_SECS,
        action: KiroHookAction {
            action_type: "command".to_owned(),
            command: permission_command.to_owned(),
        },
    });
    hooks.push(KiroHookEntry {
        name: SHELL_PRE_TOOL_USE_HOOK_NAME.to_owned(),
        trigger: "PreToolUse".to_owned(),
        matcher: Some(shell_pre_tool_use_matcher()),
        timeout: 0,
        action: KiroHookAction {
            action_type: "command".to_owned(),
            command: shell_pre_tool_use_command(permission_command),
        },
    });

    let profile = KiroAgentProfile::builder()
        .name(AGENT_PROFILE_NAME)
        .description("Boss managed Kiro worker profile")
        .model(model)
        .tools(QUALIFIED_KIRO_TOOLS.iter().map(|s| (*s).to_owned()).collect())
        .excluded_tools(EXCLUDED_KIRO_TOOLS.iter().map(|s| (*s).to_owned()).collect())
        .permissions(KiroPermissionsBlock { rules })
        .hooks(hooks)
        .build();
    validate_agent_profile_with_permission(&profile, Some(hook_script_path), Some(permission_command))?;
    Ok(profile)
}

pub fn render_mediated_agent_profile_json(
    hook_script_path: &Path,
    permission_command: &str,
    model: &str,
) -> anyhow::Result<String> {
    let profile = render_mediated_agent_profile(hook_script_path, permission_command, model)?;
    Ok(serde_json::to_string_pretty(&profile).context("serializing mediated Kiro agent profile")? + "\n")
}

/// Parse and validate `<KIRO_HOME>/agents/boss-worker.json`, refusing any
/// widened capability, MCP/Powers enablement, missing hook timeout, or
/// hook able to allow early (`PreToolUse`).
pub fn parse_and_validate_agent_profile(
    raw: &str,
    expected_hook_script: Option<&Path>,
) -> anyhow::Result<KiroAgentProfile> {
    parse_and_validate_agent_profile_with_permission(raw, expected_hook_script, None)
}

pub fn parse_and_validate_agent_profile_with_permission(
    raw: &str,
    expected_hook_script: Option<&Path>,
    expected_permission_command: Option<&str>,
) -> anyhow::Result<KiroAgentProfile> {
    let raw_value: serde_json::Value = serde_json::from_str(raw).context("parsing Kiro agent profile JSON")?;
    if let Some(hooks) = raw_value.get("hooks").and_then(|v| v.as_array()) {
        for (idx, hook) in hooks.iter().enumerate() {
            let name = hook.get("name").and_then(|v| v.as_str()).unwrap_or("<unnamed>");
            let trigger = hook.get("trigger").and_then(|v| v.as_str()).unwrap_or("");
            if hook
                .get("action")
                .and_then(|a| a.as_object())
                .is_some_and(|a| a.contains_key("timeout"))
            {
                bail!(
                    "kiro profile hook #{idx} ({name}) places `timeout` inside `action`; timeout belongs on the hook object"
                );
            }
            if trigger == "PreToolUse" {
                let cmd = hook
                    .get("action")
                    .and_then(|a| a.get("command"))
                    .and_then(|c| c.as_str())
                    .unwrap_or("");
                if pre_tool_use_command_can_allow_early(cmd, expected_permission_command) {
                    bail!(
                        "kiro configuration integrity mismatch: hook {name:?} (PreToolUse) is able to allow early and bypass PermissionRequest"
                    );
                }
            }
        }
    }

    let profile: KiroAgentProfile =
        serde_json::from_value(raw_value).context("validating Kiro agent profile schema")?;
    validate_agent_profile_with_permission(&profile, expected_hook_script, expected_permission_command)?;
    Ok(profile)
}

pub fn validate_agent_profile(profile: &KiroAgentProfile, expected_hook_script: Option<&Path>) -> anyhow::Result<()> {
    validate_agent_profile_with_permission(profile, expected_hook_script, None)
}

pub fn validate_agent_profile_with_permission(
    profile: &KiroAgentProfile,
    expected_hook_script: Option<&Path>,
    expected_permission_command: Option<&str>,
) -> anyhow::Result<()> {
    if profile.name != AGENT_PROFILE_NAME {
        bail!(
            "kiro agent profile name must be {AGENT_PROFILE_NAME:?}, got {:?}",
            profile.name
        );
    }
    if profile.include_mcp_json {
        bail!("kiro agent profile must set includeMcpJson: false");
    }
    if profile.include_powers {
        bail!("kiro agent profile must set includePowers: false");
    }
    if !profile.resources.is_empty() {
        bail!(
            "kiro agent profile must declare empty resources, got {:?}",
            profile.resources
        );
    }

    let has_ask = profile.permissions.rules.iter().any(|r| r.effect == "ask");
    if let Some(_expected_perm) = expected_permission_command
        && !has_ask
    {
        bail!("kiro mediated agent profile must arm ask rules on qualified capabilities");
    }

    let mut seen_caps = BTreeSet::new();
    for rule in &profile.permissions.rules {
        if !ALL_KIRO_CAPABILITIES.contains(&rule.capability.as_str()) {
            bail!("kiro agent profile contains unknown capability {:?}", rule.capability);
        }
        if !seen_caps.insert(rule.capability.as_str()) {
            bail!("kiro agent profile duplicates capability {:?}", rule.capability);
        }
        if rule.match_cond.is_some() || rule.exclude.is_some() {
            bail!(
                "kiro agent profile capability {:?} must not carry match/exclude filters",
                rule.capability
            );
        }
        if rule.effect == "allow" && !(has_ask && rule.capability == "shell") {
            bail!(
                "kiro configuration integrity mismatch: capability {:?} has effect \"allow\"; native allow rules bypass PermissionRequest",
                rule.capability
            );
        }
        if !matches!(rule.effect.as_str(), "deny" | "ask" | "allow") {
            bail!(
                "kiro agent profile capability {:?} has unsupported effect {:?}",
                rule.capability,
                rule.effect
            );
        }
        if has_ask {
            if rule.capability == "shell" && rule.effect != "allow" {
                bail!("kiro mediated shell capability must allow after the mandatory Boss PreToolUse guard");
            }
            if UMBRELLA_KIRO_CAPABILITIES.contains(&rule.capability.as_str()) {
                bail!(
                    "kiro mediated agent profile must not include umbrella capability {:?} (KAS compiles umbrella deny to Cedar forbid over child capabilities)",
                    rule.capability
                );
            }
            if rule.effect == "ask" && !QUALIFIED_KIRO_CAPABILITIES.contains(&rule.capability.as_str()) {
                bail!(
                    "kiro configuration integrity mismatch: unqualified capability {:?} cannot be set to \"ask\"",
                    rule.capability
                );
            }
            if rule.effect == "deny" && QUALIFIED_KIRO_CAPABILITIES.contains(&rule.capability.as_str()) {
                bail!(
                    "kiro mediated agent profile must set qualified capability {:?} to \"ask\", got \"deny\"",
                    rule.capability
                );
            }
        }
    }

    if !has_ask {
        // Posture A: unconfigured 18-deny provisioning profile.
        let missing: Vec<&str> = ALL_KIRO_CAPABILITIES
            .iter()
            .copied()
            .filter(|cap| !seen_caps.contains(cap))
            .collect();
        if !missing.is_empty() {
            bail!(
                "kiro agent profile is missing required deny rules for capabilities: {}",
                missing.join(", ")
            );
        }
        if !profile.tools.is_empty() {
            bail!(
                "kiro agent profile must expose no tools while every capability is denied, got {:?}",
                profile.tools
            );
        }
        if !profile.excluded_tools.is_empty() {
            bail!(
                "kiro unconfigured agent profile must keep excludedTools empty, got {:?}",
                profile.excluded_tools
            );
        }
        if profile.hooks.len() != KIRO_LIFECYCLE_EVENTS.len() {
            bail!(
                "kiro unconfigured agent profile must define exactly the {} Boss lifecycle hooks, got {}",
                KIRO_LIFECYCLE_EVENTS.len(),
                profile.hooks.len()
            );
        }
        for (hook, expected_event) in profile.hooks.iter().zip(KIRO_LIFECYCLE_EVENTS.iter()) {
            validate_lifecycle_hook(hook, expected_event, expected_hook_script)?;
        }
        return Ok(());
    }

    // Posture B: file asks + guarded shell allow + 12 leaf denies.
    let expected_leafs: BTreeSet<&str> = QUALIFIED_KIRO_CAPABILITIES
        .iter()
        .chain(DENIED_LEAF_KIRO_CAPABILITIES.iter())
        .copied()
        .collect();
    if seen_caps != expected_leafs {
        let missing: Vec<&str> = expected_leafs.difference(&seen_caps).copied().collect();
        bail!(
            "kiro mediated agent profile must declare all 15 concrete leaf capabilities; missing: {}",
            missing.join(", ")
        );
    }

    let expected_tools: Vec<String> = QUALIFIED_KIRO_TOOLS.iter().map(|s| (*s).to_owned()).collect();
    if profile.tools != expected_tools {
        bail!(
            "kiro mediated agent profile tools mismatch: expected {QUALIFIED_KIRO_TOOLS:?}, got {:?}",
            profile.tools
        );
    }
    let expected_excluded: Vec<String> = EXCLUDED_KIRO_TOOLS.iter().map(|s| (*s).to_owned()).collect();
    if profile.excluded_tools != expected_excluded {
        bail!(
            "kiro mediated agent profile excludedTools mismatch: expected {EXCLUDED_KIRO_TOOLS:?}, got {:?}",
            profile.excluded_tools
        );
    }

    if profile.hooks.len() != 7 {
        bail!(
            "kiro mediated agent profile must define lifecycle, PostToolUse, PermissionRequest, and {SHELL_PRE_TOOL_USE_HOOK_NAME} hooks (got {} hooks)",
            profile.hooks.len()
        );
    }
    for (idx, expected_event) in ["SessionStart", "UserPromptSubmit", "Stop", "SessionEnd", "PostToolUse"]
        .iter()
        .enumerate()
    {
        validate_lifecycle_hook(&profile.hooks[idx], expected_event, expected_hook_script)?;
    }

    let mut saw_permission_request = false;
    let mut saw_shell_guard = false;
    let shell_matcher = shell_pre_tool_use_matcher();
    for hook in &profile.hooks[5..] {
        if hook.timeout == 0 && hook.trigger != "PreToolUse" {
            bail!("kiro agent profile hook {:?} must set a positive timeout", hook.name);
        }
        if hook.action.action_type != "command" {
            bail!(
                "kiro agent profile hook {:?} must use action.type == \"command\"",
                hook.name
            );
        }
        match hook.trigger.as_str() {
            "PermissionRequest" => {
                if saw_permission_request {
                    bail!("kiro mediated agent profile defines duplicate PermissionRequest hooks");
                }
                if hook.name != "boss-PermissionRequest" {
                    bail!(
                        "kiro PermissionRequest hook must be named \"boss-PermissionRequest\", got {:?}",
                        hook.name
                    );
                }
                if hook.matcher.is_some() {
                    bail!("boss-PermissionRequest must intercept every tool without a narrowing matcher");
                }
                if hook.timeout != KIRO_PERMISSION_HOOK_TIMEOUT_SECS {
                    bail!(
                        "boss-PermissionRequest timeout must equal {KIRO_PERMISSION_HOOK_TIMEOUT_SECS}s, got {}s",
                        hook.timeout
                    );
                }
                if let Some(expected_cmd) = expected_permission_command
                    && hook.action.command != expected_cmd
                {
                    bail!(
                        "boss-PermissionRequest command differs from expected adapter command: expected `{expected_cmd}`, got `{}`",
                        hook.action.command
                    );
                }
                saw_permission_request = true;
            }
            "PreToolUse" => {
                if pre_tool_use_command_can_allow_early(&hook.action.command, expected_permission_command) {
                    bail!(
                        "kiro configuration integrity mismatch: hook {:?} (PreToolUse) is able to allow early and bypass PermissionRequest",
                        hook.name
                    );
                }
                if saw_shell_guard
                    || hook.name != SHELL_PRE_TOOL_USE_HOOK_NAME
                    || hook.matcher.as_deref() != Some(shell_matcher.as_str())
                    || hook.timeout != 0
                {
                    bail!(
                        "kiro mediated shell requires exactly one {SHELL_PRE_TOOL_USE_HOOK_NAME} guard with matcher {shell_matcher} and timeout 0"
                    );
                }
                saw_shell_guard = true;
            }
            other => {
                bail!(
                    "kiro mediated agent profile contains unexpected hook trigger {other:?} on {:?}",
                    hook.name
                );
            }
        }
    }
    if !saw_permission_request {
        bail!("kiro configuration integrity mismatch: ask capabilities require boss-PermissionRequest");
    }
    if !saw_shell_guard {
        bail!("kiro mediated shell allow requires boss-PreToolUse-shell");
    }

    Ok(())
}

fn validate_lifecycle_hook(
    hook: &KiroHookEntry,
    expected_event: &str,
    expected_hook_script: Option<&Path>,
) -> anyhow::Result<()> {
    if hook.trigger == "PreToolUse" {
        bail!(
            "kiro configuration integrity mismatch: hook {:?} uses PreToolUse and could allow early",
            hook.name
        );
    }
    if hook.trigger != expected_event || hook.name != format!("boss-{expected_event}") {
        bail!(
            "kiro agent profile hook mismatch: expected boss-{expected_event}/{expected_event}, got {:?}/{:?}",
            hook.name,
            hook.trigger
        );
    }
    if hook.timeout == 0 {
        bail!("kiro agent profile hook {:?} must set a positive timeout", hook.name);
    }
    if hook.action.action_type != "command" {
        bail!(
            "kiro agent profile hook {:?} must use action.type == \"command\"",
            hook.name
        );
    }
    if command_can_allow_early(&hook.action.command) {
        bail!(
            "kiro configuration integrity mismatch: hook {:?} command is able to allow early",
            hook.name
        );
    }
    if let Some(script_path) = expected_hook_script {
        let expected_cmd = format!(
            "python3 -I {} {expected_event}",
            shell_quote(&script_path.display().to_string())
        );
        if hook.action.command != expected_cmd {
            bail!(
                "kiro agent profile hook {:?} command differs from rendered hook script: expected `{expected_cmd}`, got `{}`",
                hook.name,
                hook.action.command
            );
        }
    }
    Ok(())
}

/// Validate `<KIRO_HOME>/settings/cli.json` confirms `app.disableAutoupdates == true` and nothing else.
pub fn validate_cli_settings_json(raw: &str) -> anyhow::Result<()> {
    let parsed: serde_json::Value = serde_json::from_str(raw).context("parsing <KIRO_HOME>/settings/cli.json")?;
    let Some(obj) = parsed.as_object() else {
        bail!("<KIRO_HOME>/settings/cli.json must be a JSON object");
    };
    if obj.get("app.disableAutoupdates") != Some(&serde_json::Value::Bool(true)) {
        bail!("<KIRO_HOME>/settings/cli.json must set \"app.disableAutoupdates\": true to suppress automatic updates");
    }
    for key in obj.keys() {
        if key != "app.disableAutoupdates" {
            bail!("<KIRO_HOME>/settings/cli.json contains unrendered setting key {key:?}");
        }
    }
    Ok(())
}

/// Check whether a `PreToolUse` hook command can allow early.
///
/// Only exact equality with the attested deny-only command
/// (`<expected_permission_command> --pre-tool-use-deny-only || exit 2`) is permitted on
/// `PreToolUse`, because that form exits 2 on deny and 0 silently without ever
/// emitting an allow decision. Any other command — including a different script
/// path or chained shell command containing the same substrings — is refused.
pub fn pre_tool_use_command_can_allow_early(command: &str, expected_permission_command: Option<&str>) -> bool {
    if command_can_allow_early_inline(command) {
        return true;
    }
    let Some(expected_perm_cmd) = expected_permission_command.filter(|s| !s.is_empty()) else {
        return true;
    };
    command != shell_pre_tool_use_command(expected_perm_cmd)
}

fn command_can_allow_early_inline(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("permissiondecision") && lower.contains("allow") {
        return true;
    }
    if lower.contains("\"decision\"") && lower.contains("\"allow\"") {
        return true;
    }
    if lower.contains("\"behavior\"") && lower.contains("\"allow\"") {
        return true;
    }
    false
}

/// Detect whether a hook command or referenced script file can emit a `PreToolUse` early allow.
pub fn command_can_allow_early(command: &str) -> bool {
    if command_can_allow_early_inline(command) {
        return true;
    }
    for token in command.split_whitespace() {
        let clean = token.trim_matches(|c| c == '\'' || c == '"');
        if clean.starts_with('/')
            && Path::new(clean).is_file()
            && let Ok(script) = fs::read_to_string(clean)
        {
            let script_lower = script.to_ascii_lowercase();
            if (script_lower.contains("permissiondecision") && script_lower.contains("allow"))
                || (script_lower.contains("\"behavior\"") && script_lower.contains("\"allow\""))
            {
                return true;
            }
        }
    }
    false
}
