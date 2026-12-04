//! Kiro agent profile (`agents/boss-worker.json`) and CLI settings (`settings/cli.json`)
//! rendering and strict validation.
//!
//! Every capability in Kiro 3.8.1's eighteen-capability vocabulary is rendered
//! with `effect: "deny"`, `tools` is empty, MCP and Powers are disabled, and
//! every lifecycle hook carries `timeout` on the hook object itself. Any hook
//! able to allow early (`PreToolUse` emitting an allow decision) is refused.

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

/// Hook timeout (seconds) placed on the top-level hook object (never inside `action`).
pub const KIRO_LIFECYCLE_HOOK_TIMEOUT_SECS: u64 = 15;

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

/// Lifecycle events wired on the Kiro worker profile in this launch seam.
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

/// Build the locked-down Kiro agent profile for `hook_script_path`.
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

    let quoted_script = shell_quote(&hook_script_path.display().to_string());
    let hooks = KIRO_LIFECYCLE_EVENTS
        .iter()
        .map(|event| KiroHookEntry {
            name: format!("boss-{event}"),
            trigger: (*event).to_owned(),
            matcher: None,
            timeout: KIRO_LIFECYCLE_HOOK_TIMEOUT_SECS,
            action: KiroHookAction {
                action_type: "command".to_owned(),
                command: format!("python3 -I {quoted_script} {event}"),
            },
        })
        .collect();

    let profile = KiroAgentProfile::builder()
        .name(AGENT_PROFILE_NAME)
        .description("Boss managed Kiro worker profile")
        .model(model)
        .permissions(KiroPermissionsBlock { rules })
        .hooks(hooks)
        .build();
    validate_agent_profile(&profile, Some(hook_script_path))?;
    Ok(profile)
}

pub fn render_agent_profile_json(hook_script_path: &Path, model: &str) -> anyhow::Result<String> {
    let profile = render_agent_profile(hook_script_path, model)?;
    Ok(serde_json::to_string_pretty(&profile).context("serializing Kiro agent profile")? + "\n")
}

/// Parse and validate `<KIRO_HOME>/agents/boss-worker.json`, refusing any
/// widened capability, MCP/Powers enablement, missing hook timeout, or
/// hook able to allow early (`PreToolUse`).
pub fn parse_and_validate_agent_profile(
    raw: &str,
    expected_hook_script: Option<&Path>,
) -> anyhow::Result<KiroAgentProfile> {
    let raw_value: serde_json::Value = serde_json::from_str(raw).context("parsing Kiro agent profile JSON")?;
    // Explicitly check for `PreToolUse` early-allow hooks or misplaced `action.timeout` even before typed parse
    // so the error message names the specific policy violation clearly.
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
                if command_can_allow_early(cmd) {
                    bail!(
                        "kiro configuration integrity mismatch: hook {name:?} (PreToolUse) is able to allow early and bypass PermissionRequest"
                    );
                }
                bail!("kiro configuration integrity mismatch: unrendered PreToolUse hook {name:?} in agent profile");
            }
        }
    }

    let profile: KiroAgentProfile =
        serde_json::from_value(raw_value).context("validating Kiro agent profile schema")?;
    validate_agent_profile(&profile, expected_hook_script)?;
    Ok(profile)
}

pub fn validate_agent_profile(profile: &KiroAgentProfile, expected_hook_script: Option<&Path>) -> anyhow::Result<()> {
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
    if !profile.tools.is_empty() {
        bail!(
            "kiro agent profile must expose no tools while every capability is denied, got {:?}",
            profile.tools
        );
    }
    if !profile.resources.is_empty() {
        bail!(
            "kiro agent profile must declare empty resources, got {:?}",
            profile.resources
        );
    }

    let mut seen_caps = BTreeSet::new();
    for rule in &profile.permissions.rules {
        if rule.effect != "deny" {
            bail!(
                "kiro agent profile capability {:?} has effect {:?}; every capability must be \"deny\" in this configuration",
                rule.capability,
                rule.effect
            );
        }
        if rule.match_cond.is_some() || rule.exclude.is_some() {
            bail!(
                "kiro agent profile capability {:?} must be an unconditional deny without match/exclude filters",
                rule.capability
            );
        }
        if !ALL_KIRO_CAPABILITIES.contains(&rule.capability.as_str()) {
            bail!("kiro agent profile contains unknown capability {:?}", rule.capability);
        }
        if !seen_caps.insert(rule.capability.as_str()) {
            bail!("kiro agent profile duplicates capability {:?}", rule.capability);
        }
    }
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

    if profile.hooks.len() != KIRO_LIFECYCLE_EVENTS.len() {
        bail!(
            "kiro agent profile must define exactly the {} Boss lifecycle hooks, got {}",
            KIRO_LIFECYCLE_EVENTS.len(),
            profile.hooks.len()
        );
    }
    for (hook, expected_event) in profile.hooks.iter().zip(KIRO_LIFECYCLE_EVENTS.iter()) {
        if hook.trigger == "PreToolUse" {
            bail!(
                "kiro configuration integrity mismatch: hook {:?} uses PreToolUse and could allow early",
                hook.name
            );
        }
        if hook.trigger != *expected_event || hook.name != format!("boss-{expected_event}") {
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

/// Detect whether a hook command or referenced script file can emit a `PreToolUse` early allow.
pub fn command_can_allow_early(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("permissiondecision") && lower.contains("allow") {
        return true;
    }
    if lower.contains("\"decision\"") && lower.contains("\"allow\"") {
        return true;
    }
    // Also inspect any absolute script token referenced on disk if readable.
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
