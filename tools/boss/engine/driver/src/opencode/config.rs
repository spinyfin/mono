//! Qualified opencode configuration and the shared Boss guard chain.

use std::path::Path;

use anyhow::Context;
use serde_json::{Value, json};

use crate::{EnvDirective, PermissionArtifacts, PermissionInput, ToolUseInterceptionConfig};

use super::launch_scope;
#[cfg(test)]
use super::profile::BEDROCK_PROFILE;
use super::profile::{OpencodeModelSpec, OpencodeProviderProfile};

pub const VERSION: &str = "1.19.6";
pub use boss_driver_model_compat::opencode::{MODEL, MODEL_OPTION};
/// Isolated-engine / mock ConverseStream override. Production leaves this
/// unset so opencode talks to AWS. Only loopback URLs are honoured.
pub const BOSS_BEDROCK_ENDPOINT_ENV: &str = "BOSS_BEDROCK_ENDPOINT";
/// opencode has no config-file key for the bash tool's default time limit (2
/// minutes, applied when a call names none); this environment variable is the
/// only knob. A call that names its own `timeout` still overrides it.
pub const BASH_DEFAULT_TIMEOUT_ENV: &str = "OPENCODE_EXPERIMENTAL_BASH_DEFAULT_TIMEOUT_MS";
/// 15 minutes: overrides opencode's 2-minute built-in default so ordinary
/// calls are not killed early while hung non-Bazel commands still end inside
/// the 30-minute stale-worker threshold. The opencode preamble separately
/// instructs workers to pass a per-call `timeout` parameter of at least
/// 7200000 ms (2 hours) for Bazel builds, tests and CI waits.
pub const BASH_DEFAULT_TIMEOUT_MS: &str = "900000";

/// Honour only loopback ConverseStream overrides. IPv6 hosts from `url`
/// are bracketed (`[::1]`), so matching is on [`url::Host`], not `host_str`.
pub(super) fn loopback_bedrock_endpoint(value: Option<&str>) -> Option<String> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(value).ok()?;
    match parsed.host()? {
        url::Host::Ipv4(addr) if addr.is_loopback() => Some(value.to_owned()),
        url::Host::Ipv6(addr) if addr.is_loopback() => Some(value.to_owned()),
        url::Host::Domain("localhost") => Some(value.to_owned()),
        _ => None,
    }
}

#[cfg(test)]
pub fn render(home: &Path) -> Value {
    render_with_endpoint(home, BEDROCK_PROFILE.default_endpoint_override().as_deref())
}

#[cfg(test)]
pub fn render_with_endpoint(home: &Path, endpoint_override: Option<&str>) -> Value {
    render_with_endpoint_for(&BEDROCK_PROFILE, home, endpoint_override)
}

#[cfg(test)]
pub fn render_with_endpoint_for(
    profile: &OpencodeProviderProfile,
    home: &Path,
    endpoint_override: Option<&str>,
) -> Value {
    render_with_endpoint_and_model(profile, &profile.model, home, endpoint_override)
}

pub fn render_with_endpoint_and_model(
    profile: &OpencodeProviderProfile,
    model: &OpencodeModelSpec,
    home: &Path,
    endpoint_override: Option<&str>,
) -> Value {
    let mut options = serde_json::Map::new();
    if let Some(region) = profile.aws_region {
        options.insert("region".to_owned(), json!(region));
    }
    if let Some(endpoint) = loopback_bedrock_endpoint(endpoint_override) {
        let key = if profile.slug == boss_protocol::DRIVER_SLUG_OPENROUTER {
            "baseURL"
        } else {
            "endpoint"
        };
        options.insert(key.to_owned(), json!(endpoint));
    }
    let mut provider_entry = serde_json::Map::new();
    if let Some(sdk_package) = profile.sdk_package {
        provider_entry.insert("npm".to_owned(), json!(sdk_package));
    }
    provider_entry.insert("options".to_owned(), Value::Object(options));
    provider_entry.insert(
        "models".to_owned(),
        json!({
            model.id: {
                "name": model.display_name,
                "tool_call": true,
                "reasoning": model.reasoning
                    && !(profile.slug == boss_protocol::DRIVER_SLUG_BEDROCK
                        && super::bedrock_opencode_skip_low_reasoning_effort_enabled()),
                "limit": {
                    "context": model.context_limit,
                    "output": model.output_limit,
                }
            }
        }),
    );
    let mut providers = serde_json::Map::new();
    providers.insert(profile.opencode_provider_id.to_owned(), Value::Object(provider_entry));
    json!({
        "model": model.option, "small_model": model.option,
        "enabled_providers": [profile.opencode_provider_id],
        "plugin": [url::Url::from_file_path(home.join(profile.plugin_filename)).expect("absolute opencode home").as_str()],
        "instructions": [home.join("AGENTS.md")],
        "permission": {"*": "allow", "task": "allow", "question": "deny", "webfetch": "deny", "websearch": "deny"},
        "snapshot": false, "lsp": false, "formatter": false,
        "provider": Value::Object(providers),
    })
}

pub fn telemetry_home(home: &Path) -> std::path::PathBuf {
    home.join("sessions")
}

#[cfg(test)]
pub fn environment(home: &Path) -> anyhow::Result<Vec<EnvDirective>> {
    let host_tools = crate::scoped_home::HostToolPaths::resolve()?;
    Ok(environment_with(home, &host_tools))
}

#[cfg(test)]
pub(crate) fn environment_with(home: &Path, host_tools: &crate::scoped_home::HostToolPaths) -> Vec<EnvDirective> {
    environment_with_for(&BEDROCK_PROFILE, home, host_tools)
}

pub(crate) fn environment_with_for(
    profile: &OpencodeProviderProfile,
    home: &Path,
    host_tools: &crate::scoped_home::HostToolPaths,
) -> Vec<EnvDirective> {
    let mut env = host_tools.env_directives();
    // Never inherit another provider, endpoint, profile, or plugin override.
    let unset_keys: std::collections::BTreeSet<String> = std::env::vars_os()
        .filter_map(|(key, _)| {
            let key = key.to_str()?;
            profile
                .env_unset_prefixes
                .iter()
                .any(|prefix| key.starts_with(prefix))
                .then(|| key.to_owned())
        })
        .collect();
    env.extend(unset_keys.into_iter().map(EnvDirective::Unset));
    for (key, path) in [
        ("HOME", home.join("home")),
        ("XDG_CONFIG_HOME", home.join("xdg/config")),
        ("XDG_DATA_HOME", home.join("xdg/data")),
        ("XDG_CACHE_HOME", home.join("xdg/cache")),
        ("XDG_STATE_HOME", home.join("xdg/state")),
        // Telemetry must survive home reclamation alongside the ACP journal.
        ("OPENCODE_BOSS_HOME", telemetry_home(home)),
        ("OPENCODE_BOSS_GUARDS", home.join("guards.json")),
    ] {
        env.push(EnvDirective::Set(key.to_owned(), path.display().to_string()));
    }
    env.push(EnvDirective::Set(
        BASH_DEFAULT_TIMEOUT_ENV.to_owned(),
        BASH_DEFAULT_TIMEOUT_MS.to_owned(),
    ));
    for key in [
        "OPENCODE_DISABLE_AUTOUPDATE",
        "OPENCODE_DISABLE_MODELS_FETCH",
        "OPENCODE_DISABLE_PROJECT_CONFIG",
        "OPENCODE_DISABLE_DEFAULT_PLUGINS",
        "OPENCODE_DISABLE_EXTERNAL_SKILLS",
        "OPENCODE_DISABLE_LSP_DOWNLOAD",
        "OPENCODE_DISABLE_CLAUDE_CODE",
    ] {
        env.push(EnvDirective::Set(key.to_owned(), "1".to_owned()));
    }
    if let Some(region) = profile.aws_region {
        for (key, value) in [
            ("AWS_EC2_METADATA_DISABLED", "true"),
            ("AWS_CONFIG_FILE", "/dev/null"),
            ("AWS_SHARED_CREDENTIALS_FILE", "/dev/null"),
            ("AWS_REGION", region),
        ] {
            env.push(EnvDirective::Set(key.to_owned(), value.to_owned()));
        }
    }
    env.push(EnvDirective::ExportFromFile(
        profile.credential_env_var.to_owned(),
        home.join(profile.credential_filename),
    ));
    env
}

#[cfg(test)]
pub fn permissions(input: &PermissionInput) -> anyhow::Result<PermissionArtifacts> {
    let home = super::home::home_for_run(&input.run_id)?;
    permissions_in(&home, input)
}

#[cfg(test)]
pub(crate) fn permissions_in(home: &Path, input: &PermissionInput) -> anyhow::Result<PermissionArtifacts> {
    permissions_in_for(&BEDROCK_PROFILE, home, input)
}

pub(crate) fn permissions_in_for(
    profile: &OpencodeProviderProfile,
    home: &Path,
    input: &PermissionInput,
) -> anyhow::Result<PermissionArtifacts> {
    if profile.slug == boss_protocol::DRIVER_SLUG_OPENROUTER {
        super::openrouter::check_enabled()?;
    }
    launch_scope::check_permission_input(profile.display_name, input)?;
    let interception = ToolUseInterceptionConfig::from_permission_input(input);
    let path_guard = input
        .path_guard_script
        .as_ref()
        .context("opencode requires the materialized path guard")?;
    let mut guards = crate::hook_guards::guard_commands(&interception);
    guards.push(crate::hook_guards::Guard {
        name: "tool-surface",
        command: crate::hook_guards::tool_surface_guard_command(input.feature_flags_path.as_deref()),
        matcher: "Bash",
        timeout_sec: None,
        run_once: false,
    });
    // The same path parser protects secrets, plugin, config and journal, including
    // accesses through symlinks and shell wrappers, for root and task subagents.
    guards.push(crate::hook_guards::Guard {
        name: "opencode-private-path",
        command: format!(
            "BOSS_DATA_DIR={} python3 {}",
            boss_ssh_transport::shell_quote(&home.display().to_string()),
            boss_ssh_transport::shell_quote(&path_guard.display().to_string())
        ),
        matcher: "*",
        timeout_sec: None,
        run_once: false,
    });
    let timeout_sec = guards.iter().map(|g| g.timeout_sec.unwrap_or(30)).sum::<u64>() * 5;
    let policy = home.join("guard-policy.json");
    let records: Vec<Value> = guards
        .into_iter()
        .map(|g| {
            json!({
                "name": g.name, "command": g.command, "matcher": g.matcher,
                "timeout_sec": g.timeout_sec.unwrap_or(30), "run_once": g.run_once
            })
        })
        .collect();
    crate::initial_prompt::write_private(
        &policy,
        &serde_json::to_vec(&json!({"guards": records, "diagnostics": true}))?,
    )?;
    let adapter = home.join("guard-adapter.py");
    crate::initial_prompt::write_private(&adapter, structural_guard().as_bytes())?;
    let mut argv = vec!["/usr/bin/env".to_owned()];
    if let Some(flags_path) = input.feature_flags_path.as_deref() {
        argv.push(format!(
            "{}={}",
            crate::github_repo_admin_guard::FEATURE_FLAGS_PATH_ENV,
            flags_path.display()
        ));
    }
    argv.push("python3".to_owned());
    argv.push(adapter.display().to_string());
    argv.push(policy.display().to_string());
    let path = home.join("guards.json");
    crate::initial_prompt::write_private(
        &path,
        &serde_json::to_vec(&json!([{
            "name": "opencode-structural", "argv": argv, "matcher": "*", "timeout_sec": timeout_sec
        }]))?,
    )?;
    Ok(PermissionArtifacts {
        config_files: vec![path, policy, adapter],
        ..Default::default()
    })
}

fn structural_guard() -> String {
    crate::guard_python::with_command_tokenizer(
        r#"
import json, os, re, shlex, signal, subprocess, sys
EXPORTED_PATH_VARS = ('BOSS_BIN', 'CUBE_BIN', 'CHECKLEFT_BIN', 'HOME')
def fail_closed(reason):
    print(json.dumps({'decision': 'block', 'reason': str(reason)}))
    sys.exit(2)
# FEATURE_FLAG_READER_FRAGMENT
# COMMAND_TOKENIZER_FRAGMENT
# NESTED_SHELL_BODIES_FRAGMENT
# ADAPTER_SHELL_HELPERS_FRAGMENT
try:
    payload = json.load(sys.stdin)
    command = payload.get('tool_input', {}).get('command', '')
    if payload.get('tool_name') == 'Bash' and not isinstance(command, str):
        fail_closed('Expected a shell command')
    for body in inspected_commands(command if payload.get('tool_name') == 'Bash' else ''):
        groups = command_groups(body)
        reject_trusted_rebinding(body, groups)
        for group in groups:
            if group.error:
                fail_closed(group.error)
            rest = strip_prefixes(group)
            if not rest:
                continue
            if any(os.path.basename(t) == 'sudo' for t in group):
                fail_closed('sudo is structurally denied for Boss workers')
            if os.path.basename(rest[0]) in ('bossctl', 'bossctl-offline'):
                fail_closed('bossctl is coordinator-only')
            if is_recursive_rm(rest):
                fail_closed('destructive recursive removal is structurally denied')
    with open(sys.argv[1]) as source:
        policy = json.load(source)
    def reject_rewrite(*args):
        fail_closed('Guard requested an unsupported input rewrite')
    run_guards_shared(policy, payload, fail_closed, reject_rewrite)
    print(json.dumps({'decision': 'approve'}))
except Exception as error:
    fail_closed(error)
"#,
    )
}
