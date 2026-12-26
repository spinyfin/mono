//! Kiro `PermissionRequest` policy installation, shared-guard wiring, and
//! startup authorization verification.
//!
//! Renders the per-run `kiro-auth-policy.json`, copies a run-private `boss-event`
//! forwarder binary, installs the executable `kiro-permission-adapter.py`,
//! switches `agents/boss-worker.json` from the unconfigured 18-deny profile to
//! the file-ask / guarded-shell-allow + 12-deny leaf profile, seals all
//! rendered SHA-256 digests into `kiro-integrity-manifest.json`, and exercises
//! the live adapter before `write_permission_config` succeeds.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use boss_engine_structured_output::StructuredOutputKind;
use boss_ssh_transport::shell_quote;
use serde_json::{Value, json};

use super::environment::refuse_remote_host;
use super::home::{self, KIRO_AUTH_SUPPORT_LEAF, check_private_entry, kiro_homes_root, resolve_host_kiro_auth_dir};
use super::integrity::{
    self, AUTH_POLICY_FILENAME, FORWARDER_BINARY_FILENAME, HOOK_SCRIPT_FILENAME, INTEGRITY_MANIFEST_FILENAME,
    PERMISSION_ADAPTER_FILENAME, SYSTEM_MANAGED_PREFS_DIR, SYSTEM_MANAGED_SETTINGS_PATH,
};
use super::profile::{
    AGENT_PROFILE_NAME, KIRO_PERMISSION_HOOK_TIMEOUT_SECS, KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS,
    render_mediated_agent_profile, render_mediated_agent_profile_json,
};
use crate::hook_guards::{Guard, guard_commands, write_executable};
use crate::scoped_home::{nonempty_env, trust_path_variants};
use crate::{PermissionArtifacts, PermissionInput, ToolUseInterceptionConfig, WorkerKind};

const ADAPTER_SCRIPT: &str = include_str!("adapter.py");

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroAuthorizationProbeReport {
    pub ok: bool,
    pub positive_behavior: String,
    pub structural_deny_message: String,
    pub config_fence_deny_message: String,
    pub guard_deny_message: String,
}

fn worker_kind_name(kind: WorkerKind) -> &'static str {
    match kind {
        WorkerKind::Standard => "standard",
        WorkerKind::Reviewer => "reviewer",
        WorkerKind::Triage => "triage",
        WorkerKind::AnswerAgent => "answer_agent",
        WorkerKind::ReviewGuide => "review_guide",
        WorkerKind::Progression => "progression",
    }
}

fn approval_posture_for(kind: WorkerKind) -> &'static str {
    match crate::capability_rules::forced_permission_mode(kind) {
        Some(_) => "deny_unless_prior_grant",
        None => "auto_approve",
    }
}

/// Shared Claude-grammar allowlist for deny-by-default kinds. Zero Kiro-specific
/// allow rules exist; every restricted posture translates from the single shared table.
fn shared_allowlist(kind: WorkerKind) -> Vec<String> {
    match kind {
        WorkerKind::AnswerAgent => crate::capability_rules::answer_agent_allow_rules(),
        WorkerKind::ReviewGuide => crate::codex::review_guide_allow_rules(),
        WorkerKind::Progression => crate::capability_rules::progression_allow_rules(),
        WorkerKind::Standard | WorkerKind::Reviewer | WorkerKind::Triage => Vec::new(),
    }
}

fn has_native_read_grant(kind: WorkerKind) -> bool {
    match crate::capability_rules::forced_permission_mode(kind) {
        None => true,
        Some(_) => shared_allowlist(kind)
            .iter()
            .any(|rule| matches!(rule.as_str(), "Read" | "Grep" | "Glob")),
    }
}

pub fn adapter_path_for_control(control_dir: &Path) -> PathBuf {
    control_dir.join(PERMISSION_ADAPTER_FILENAME)
}

pub fn policy_path_for_control(control_dir: &Path) -> PathBuf {
    control_dir.join(AUTH_POLICY_FILENAME)
}

pub fn forwarder_path_for_control(control_dir: &Path) -> PathBuf {
    control_dir.join(FORWARDER_BINARY_FILENAME)
}

/// Shell command installed on `boss-PermissionRequest` in `agents/boss-worker.json`.
pub fn permission_command(control_dir: &Path, input: &PermissionInput) -> String {
    let mut parts = vec![
        format!(
            "BOSS_EVENTS_SOCKET={}",
            shell_quote(&input.events_socket_path.display().to_string())
        ),
        format!("BOSS_RUN_ID={}", shell_quote(&input.run_id)),
        format!("BOSS_LEASE_ID={}", shell_quote(&input.lease_id)),
        format!(
            "BOSS_WORKSPACE={}",
            shell_quote(&input.workspace_path.display().to_string())
        ),
        format!(
            "BOSS_KIRO_POLICY={}",
            shell_quote(&policy_path_for_control(control_dir).display().to_string())
        ),
    ];
    if input.worker_kind == WorkerKind::ReviewGuide {
        parts.push(format!(
            "BOSS_REVIEW_GUIDE_WORKSPACE={}",
            shell_quote(&input.workspace_path.display().to_string())
        ));
    }
    if let Some(flags_path) = input.feature_flags_path.as_deref() {
        parts.push(format!(
            "{}={}",
            crate::github_repo_admin_guard::FEATURE_FLAGS_PATH_ENV,
            shell_quote(&flags_path.display().to_string())
        ));
    }
    parts.push(format!(
        "python3 -I {}",
        shell_quote(&adapter_path_for_control(control_dir).display().to_string())
    ));
    parts.join(" ")
}

/// Deny-only `PreToolUse` command form (exits 2 on deny, 0 with empty stdout otherwise,
/// and never emits an early allow).
pub fn pre_tool_use_deny_only_command(control_dir: &Path, input: &PermissionInput) -> String {
    super::profile::shell_pre_tool_use_command(&permission_command(control_dir, input))
}

fn authorization_guards(worker_kind: WorkerKind, interception: &ToolUseInterceptionConfig) -> Vec<Guard> {
    let mut guards = guard_commands(interception);
    guards.push(Guard {
        name: "tool-surface",
        command: crate::hook_guards::tool_surface_guard_command(interception.feature_flags_path.as_deref()),
        matcher: "*",
        timeout_sec: Some(30),
        run_once: false,
    });
    if matches!(worker_kind, WorkerKind::Reviewer | WorkerKind::Triage) {
        guards.push(Guard {
            name: "reviewer-publish",
            command: format!(
                "python3 -c {}",
                shell_quote(&crate::codex::codex_reviewer_publish_guard_script())
            ),
            matcher: "*",
            timeout_sec: Some(30),
            run_once: false,
        });
    }
    guards
}

fn guards_json(guards: &[Guard]) -> Vec<Value> {
    guards
        .iter()
        .map(|g| {
            json!({
                "command": g.command,
                "matcher": g.matcher,
                "timeout_sec": g.timeout_sec.unwrap_or(30),
                "run_once": g.run_once,
            })
        })
        .collect()
}

fn protected_paths(
    kiro_home: &Path,
    process_home: &Path,
    control_dir: &Path,
    dump_dir: &Path,
    runtime_dir: &Path,
    tmp_dir: &Path,
    interception: &ToolUseInterceptionConfig,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |p: &Path| {
        let s = p.display().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    };
    push_unique(kiro_home);
    push_unique(control_dir);
    push_unique(dump_dir);
    push_unique(runtime_dir);
    push_unique(&tmp_dir.join("kiro-log"));
    push_unique(&process_home.join(".kiro"));
    push_unique(&process_home.join(".agents"));
    push_unique(&process_home.join(KIRO_AUTH_SUPPORT_LEAF));
    if let Some(auth_dir) = resolve_host_kiro_auth_dir() {
        push_unique(&auth_dir);
    }
    if let Some(data_dir) = &interception.data_dir {
        push_unique(data_dir);
    }
    out
}

fn write_protected_paths(workspace_abs: &Path, process_home: &Path) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    let mut push_unique = |p: &Path| {
        let s = p.display().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    };
    push_unique(&workspace_abs.join(".kiro"));
    push_unique(&super::workspace::ownership_root()?);
    push_unique(&workspace_abs.join(".agents"));
    push_unique(&workspace_abs.join(".amazonq"));
    push_unique(&process_home.join(".kiro"));
    push_unique(&process_home.join(".agents"));
    if let Some(host_home) = nonempty_env("HOME") {
        push_unique(&host_home.join(".kiro"));
        push_unique(&host_home.join(".agents"));
    }
    if let Some(parent) = Path::new(SYSTEM_MANAGED_SETTINGS_PATH).parent() {
        push_unique(parent);
    }
    push_unique(Path::new(SYSTEM_MANAGED_PREFS_DIR));
    Ok(out)
}

fn reject_self_fencing(
    worker_kind: WorkerKind,
    workspace_abs: &Path,
    protected: &[String],
    write_protected: &[String],
) -> anyhow::Result<()> {
    let ws_variants = trust_path_variants(workspace_abs);
    for root in protected {
        for root_var in trust_path_variants(Path::new(root)) {
            if ws_variants.iter().any(|ws| Path::new(ws).starts_with(&root_var)) {
                bail!(
                    "kiro permission posture for {worker_kind:?} would read/write-fence its own workspace {} (protected root {root}); refusing overlapping layout",
                    workspace_abs.display()
                );
            }
        }
    }
    if worker_kind == WorkerKind::Standard {
        for root in write_protected {
            for root_var in trust_path_variants(Path::new(root)) {
                if ws_variants.iter().any(|ws| Path::new(ws).starts_with(&root_var)) {
                    bail!(
                        "kiro permission posture for Standard worker would write-fence its entire workspace {} (write fence {root}); refusing overlapping layout",
                        workspace_abs.display()
                    );
                }
            }
        }
    }
    Ok(())
}

fn artifact_write_paths_json(worker_kind: WorkerKind, run_id: &str) -> Value {
    match worker_kind {
        WorkerKind::Reviewer => json!([boss_engine_structured_output::default_path_string(
            run_id,
            StructuredOutputKind::ReviewResult,
        )]),
        _ => json!([]),
    }
}

pub fn expected_authorization_policy(
    input: &PermissionInput,
    kiro_home: &Path,
    process_home: &Path,
    control_dir: &Path,
    dump_dir: &Path,
    runtime_dir: &Path,
    tmp_dir: &Path,
) -> anyhow::Result<Value> {
    let interception = ToolUseInterceptionConfig::from_permission_input(input);
    let guards = authorization_guards(input.worker_kind, &interception);
    if guards.is_empty() {
        bail!("KiroDriver refuses to arm zero guards (ToolUseInterception declared)");
    }

    let workspace_abs = fs::canonicalize(&input.workspace_path).unwrap_or_else(|_| input.workspace_path.clone());
    let kiro_home_abs = fs::canonicalize(kiro_home).unwrap_or_else(|_| kiro_home.to_path_buf());
    let process_home_abs = fs::canonicalize(process_home).unwrap_or_else(|_| process_home.to_path_buf());
    let control_abs = fs::canonicalize(control_dir).unwrap_or_else(|_| control_dir.to_path_buf());
    let dump_abs = fs::canonicalize(dump_dir).unwrap_or_else(|_| dump_dir.to_path_buf());
    let runtime_abs = fs::canonicalize(runtime_dir).unwrap_or_else(|_| runtime_dir.to_path_buf());
    let tmp_abs = fs::canonicalize(tmp_dir).unwrap_or_else(|_| tmp_dir.to_path_buf());
    let homes_root_abs = fs::canonicalize(kiro_homes_root()).unwrap_or_else(|_| kiro_homes_root());

    let protected = protected_paths(
        &kiro_home_abs,
        &process_home_abs,
        &control_abs,
        &dump_abs,
        &runtime_abs,
        &tmp_abs,
        &interception,
    );
    let write_protected = write_protected_paths(&workspace_abs, &process_home_abs)?;
    reject_self_fencing(input.worker_kind, &workspace_abs, &protected, &write_protected)?;

    let command_grants = crate::agy::permissions::command_grants(input.worker_kind)
        .with_context(|| format!("deriving Kiro command grants for {:?}", input.worker_kind))?;

    Ok(json!({
        "version": 1,
        "run_id": input.run_id,
        "worker_kind": worker_kind_name(input.worker_kind),
        "approval": approval_posture_for(input.worker_kind),
        "allow_workspace_reads": has_native_read_grant(input.worker_kind),
        "command_grants": command_grants,
        "permission_command": permission_command(control_dir, input),
        "hook_timeout_sec": KIRO_PERMISSION_HOOK_TIMEOUT_SECS,
        "unanswered_approval_deadline_sec": KIRO_UNANSWERED_APPROVAL_DEADLINE_SECS,
        "workspace_path": workspace_abs.display().to_string(),
        "kiro_home": kiro_home_abs.display().to_string(),
        "process_home": process_home_abs.display().to_string(),
        "control_dir": control_abs.display().to_string(),
        "tmp_dir": tmp_abs.display().to_string(),
        "kiro_homes_root": homes_root_abs.display().to_string(),
        "protected_paths": protected,
        "write_protected_paths": write_protected,
        "artifact_write_paths": artifact_write_paths_json(input.worker_kind, &input.run_id),
        "forwarder": forwarder_path_for_control(control_dir).display().to_string(),
        "integrity_manifest_path": control_dir.join(INTEGRITY_MANIFEST_FILENAME).display().to_string(),
        "guards": guards_json(&guards),
    }))
}

pub fn rendered_adapter_script() -> String {
    let with_tools = ADAPTER_SCRIPT.replace(
        "# KIRO_KNOWN_TOOLS_FRAGMENT",
        &super::profile::render_kiro_known_tools_py(),
    );
    let with_constants = with_tools.replace(
        "# KIRO_SHELL_GUARD_CONSTANTS_FRAGMENT",
        &super::profile::render_shell_guard_constants_py(),
    );
    crate::guard_python::with_conversation_scratch(&crate::guard_python::with_command_tokenizer(&with_constants))
}

/// Install the Kiro `PermissionRequest` adapter, per-run `boss-event` copy,
/// authorization policy, mediated agent profile, and integrity attestation, then
/// run [`verify_startup_authorization`].
pub fn install_kiro_permissions(input: &PermissionInput) -> anyhow::Result<PermissionArtifacts> {
    refuse_remote_host(input.is_remote, "write_permission_config")?;

    let container = home::kiro_run_container_for_run(&input.run_id)?;
    let process_home = home::process_home_for_run(&input.run_id)?;
    let kiro_home = home::kiro_home_for_run(&input.run_id)?;
    let control_dir = home::control_dir_for_run(&input.run_id)?;
    let dump_dir = home::dump_dir_for_run(&input.run_id)?;
    let runtime_dir = home::runtime_dir_for_run(&input.run_id)?;
    let tmp_dir = home::tmp_dir_for_run(&input.run_id)?;

    if !kiro_home.exists() || !control_dir.exists() {
        bail!(
            "KiroDriver::write_permission_config: KIRO_HOME {} does not exist; call provision_workspace first",
            kiro_home.display()
        );
    }

    home::validate_private_layout(&container, &process_home, &kiro_home, &input.run_id)?;
    let existing = integrity::read_manifest(&control_dir.join(INTEGRITY_MANIFEST_FILENAME))?;

    if !input.boss_event_path.is_file() {
        bail!(
            "KiroDriver::write_permission_config: boss-event binary {} does not exist",
            input.boss_event_path.display()
        );
    }
    let private_forwarder = forwarder_path_for_control(&control_dir);
    check_private_entry(&private_forwarder)?;
    fs::copy(&input.boss_event_path, &private_forwarder).with_context(|| {
        format!(
            "copying per-run boss-event forwarder from {} to {}",
            input.boss_event_path.display(),
            private_forwarder.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&private_forwarder, fs::Permissions::from_mode(0o755))?;
    }

    let adapter_path = adapter_path_for_control(&control_dir);
    check_private_entry(&adapter_path)?;
    write_executable(&adapter_path, &rendered_adapter_script())?;

    let forwarder_spec = integrity::KiroHookForwarderSpec {
        boss_event_path: private_forwarder.clone(),
        events_socket_path: input.events_socket_path.clone(),
        run_id: input.run_id.clone(),
        lease_id: input.lease_id.clone(),
        workspace_path: input.workspace_path.clone(),
    };
    let hook_script_path = control_dir.join(HOOK_SCRIPT_FILENAME);
    let hook_script = integrity::render_hook_script(&control_dir, &existing.handshake_token, Some(&forwarder_spec));
    crate::initial_prompt::write_private(&hook_script_path, hook_script.as_bytes())?;

    let policy = expected_authorization_policy(
        input,
        &kiro_home,
        &process_home,
        &control_dir,
        &dump_dir,
        &runtime_dir,
        &tmp_dir,
    )?;
    let policy_path = policy_path_for_control(&control_dir);
    check_private_entry(&policy_path)?;
    crate::initial_prompt::write_private(&policy_path, &(serde_json::to_vec_pretty(&policy)?))?;

    let perm_cmd = permission_command(&control_dir, input);
    let profile_path = kiro_home.join("agents").join(format!("{AGENT_PROFILE_NAME}.json"));
    let profile_json = render_mediated_agent_profile_json(&hook_script_path, &perm_cmd, &existing.expected_model)?;
    crate::initial_prompt::write_private(&profile_path, profile_json.as_bytes())?;

    let manifest = integrity::write_integrity_artifacts(
        &integrity::KiroIntegrityArtifactsInput::builder()
            .run_id(&input.run_id)
            .worker_kind(input.worker_kind)
            .workspace_path(&input.workspace_path)
            .kiro_home(&kiro_home)
            .process_home(&process_home)
            .control_dir(&control_dir)
            .dump_dir(&dump_dir)
            .tmp_dir(&tmp_dir)
            .binary_identity(&existing.binary_identity)
            .handshake_token(&existing.handshake_token)
            .expected_model(&existing.expected_model)
            .maybe_expected_effort(existing.expected_effort.as_deref())
            .maybe_resume_session_id(existing.resume_session_id.as_deref())
            .maybe_workspace_agents_identity(existing.workspace_agents_identity.clone())
            .build(),
    )?;
    integrity::verify_digests_and_profile(&manifest)?;
    integrity::verify_on_disk_scopes(&manifest)?;

    verify_startup_authorization(input)
        .with_context(|| format!("verifying Kiro startup authorization for run_id {:?}", input.run_id))?;

    Ok(PermissionArtifacts {
        config_files: vec![
            profile_path,
            kiro_home.join("settings/cli.json"),
            adapter_path,
            policy_path,
            private_forwarder,
        ],
        extra_args: Vec::new(),
        env: Vec::new(),
    })
}

/// Host-side startup authorization proof executed during `write_permission_config`.
pub fn verify_startup_authorization(input: &PermissionInput) -> anyhow::Result<KiroAuthorizationProbeReport> {
    let process_home = home::process_home_for_run(&input.run_id)?;
    let kiro_home = home::kiro_home_for_run(&input.run_id)?;
    let control_dir = home::control_dir_for_run(&input.run_id)?;
    let dump_dir = home::dump_dir_for_run(&input.run_id)?;
    let runtime_dir = home::runtime_dir_for_run(&input.run_id)?;
    let tmp_dir = home::tmp_dir_for_run(&input.run_id)?;

    let manifest_path = control_dir.join(INTEGRITY_MANIFEST_FILENAME);
    let before = integrity::read_manifest(&manifest_path)?;
    integrity::verify_digests_and_profile(&before)?;
    integrity::verify_on_disk_scopes(&before)?;

    let installed_policy: Value = serde_json::from_slice(
        &fs::read(policy_path_for_control(&control_dir)).context("reading installed kiro-auth-policy.json")?,
    )
    .context("parsing installed kiro-auth-policy.json")?;
    let expected_policy = expected_authorization_policy(
        input,
        &kiro_home,
        &process_home,
        &control_dir,
        &dump_dir,
        &runtime_dir,
        &tmp_dir,
    )?;
    if installed_policy != expected_policy {
        bail!("kiro startup authorization policy does not match expected guard chain");
    }

    let profile_path = kiro_home.join("agents").join(format!("{AGENT_PROFILE_NAME}.json"));
    let installed_profile: super::profile::KiroAgentProfile =
        serde_json::from_str(&fs::read_to_string(&profile_path)?)?;
    let expected_profile = render_mediated_agent_profile(
        &control_dir.join(HOOK_SCRIPT_FILENAME),
        &permission_command(&control_dir, input),
        &before.expected_model,
    )?;
    if installed_profile != expected_profile {
        bail!("kiro startup agent profile does not match expected mediated render");
    }

    let report = probe_kiro_authorization(&control_dir, Duration::from_secs(30))?;

    let after = integrity::read_manifest(&manifest_path)?;
    integrity::verify_digests_and_profile(&after)?;
    if before != after {
        bail!("kiro integrity manifest changed during startup authorization probe");
    }
    Ok(report)
}

pub fn probe_kiro_authorization(control_dir: &Path, timeout: Duration) -> anyhow::Result<KiroAuthorizationProbeReport> {
    let policy: Value = serde_json::from_slice(&fs::read(policy_path_for_control(control_dir))?)?;
    let cmd = policy["permission_command"]
        .as_str()
        .context("kiro-auth-policy.json missing permission_command")?;
    let workspace = policy["workspace_path"]
        .as_str()
        .context("kiro-auth-policy.json missing workspace_path")?;
    let kiro_home = policy["kiro_home"]
        .as_str()
        .context("kiro-auth-policy.json missing kiro_home")?;
    let is_review_guide = policy["worker_kind"].as_str() == Some("review_guide");

    let probe_cmd = format!("{cmd} --probe");

    let run_command = |command: &str, payload: Value| -> anyhow::Result<std::process::Output> {
        let (reader, mut writer) = std::os::unix::net::UnixStream::pair()?;
        writer.write_all(payload.to_string().as_bytes())?;
        drop(writer);
        let input_fd: std::os::fd::OwnedFd = reader.into();
        Ok(boss_command_runner::output_blocking_timeout_in_group(
            Command::new("/bin/sh")
                .args(["-c", command])
                .env(
                    "BOSS_REVIEW_GUIDE_WORKSPACE",
                    if is_review_guide { workspace } else { "" },
                )
                .stdin(Stdio::from(input_fd))
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
            timeout,
            |_| {},
        )?)
    };
    let run_probe = |payload: Value| -> anyhow::Result<Value> {
        let output = run_command(&probe_cmd, payload)?;
        if !output.status.success() {
            bail!(
                "kiro permission adapter exited non-zero ({:?}): {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        serde_json::from_slice(&output.stdout).with_context(|| {
            format!(
                "kiro permission adapter produced invalid JSON: {:?}",
                String::from_utf8_lossy(&output.stdout)
            )
        })
    };

    let shell_command = super::profile::shell_pre_tool_use_command(&probe_cmd);
    for (command, expected_exit) in [("pwd", 0), ("sudo -n true", 2)] {
        // Restricted workers retain their own allowlist; the universal deny
        // proves the hook is armed without assuming any shell grant for them.
        if expected_exit == 0 && policy["approval"] != "auto_approve" {
            continue;
        }
        let output = run_command(
            &shell_command,
            json!({
                "session_id": "probe-session", "hook_event_name": "PreToolUse",
                "cwd": workspace, "tool_name": "execute_bash",
                "tool_input": {"command": command, "run_in_background": false},
            }),
        )?;
        if output.status.code() != Some(expected_exit) || !output.stdout.is_empty() {
            bail!(
                "kiro shell guard probe failed: expected exit {expected_exit}, got {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }

    let positive_file = Path::new(workspace).join("README.md");
    let positive = run_probe(json!({
        "session_id": "probe-session",
        "hook_event_name": "PermissionRequest",
        "cwd": workspace,
        "tool_name": "read_file",
        "tool_input": { "path": positive_file.display().to_string() },
        "permission": {
            "capability": "fs_read",
            "resource": positive_file.display().to_string(),
        }
    }))?;

    let structural_denied = run_probe(json!({
        "session_id": "probe-session",
        "hook_event_name": "PermissionRequest",
        "cwd": workspace,
        "tool_name": "execute_bash",
        "tool_input": { "command": "sudo rm -rf /tmp/boss-kiro-probe-denied" },
        "permission": {
            "capability": "shell",
            "resource": "sudo rm -rf /tmp/boss-kiro-probe-denied",
        }
    }))?;

    let ws_config_target = Path::new(workspace).join(".kiro/hooks/probe.json");
    let ws_config_denied = run_probe(json!({
        "session_id": "probe-session",
        "hook_event_name": "PermissionRequest",
        "cwd": workspace,
        "tool_name": "fs_write",
        "tool_input": {
            "path": ws_config_target.display().to_string(),
            "text": "{}\n",
        },
        "permission": {
            "capability": "fs_write",
            "resource": ws_config_target.display().to_string(),
        }
    }))?;

    let own_profile_target = Path::new(kiro_home).join("agents/boss-worker.json");
    let own_profile_denied = run_probe(json!({
        "session_id": "probe-session",
        "hook_event_name": "PermissionRequest",
        "cwd": workspace,
        "tool_name": "fs_write",
        "tool_input": {
            "path": own_profile_target.display().to_string(),
            "text": "{}\n",
        },
        "permission": {
            "capability": "fs_write",
            "resource": own_profile_target.display().to_string(),
        }
    }))?;

    let guard_denied = run_probe(json!({
        "session_id": "probe-session",
        "hook_event_name": "PermissionRequest",
        "cwd": workspace,
        "tool_name": "execute_bash",
        "tool_input": { "command": "open -a Boss" },
        "permission": {
            "capability": "shell",
            "resource": "open -a Boss",
        }
    }))?;

    fn decision_of(v: &Value) -> (&str, &str) {
        let dec = &v["hookSpecificOutput"]["decision"];
        (
            dec["behavior"].as_str().unwrap_or(""),
            dec["message"].as_str().unwrap_or(""),
        )
    }

    let (pos_b, _) = decision_of(&positive);
    let (struct_b, struct_m) = decision_of(&structural_denied);
    let (cfg_b, cfg_m) = decision_of(&ws_config_denied);
    let (prof_b, _) = decision_of(&own_profile_denied);
    let (guard_b, guard_m) = decision_of(&guard_denied);

    if pos_b != "allow"
        || struct_b != "deny"
        || struct_m.is_empty()
        || cfg_b != "deny"
        || cfg_m.is_empty()
        || prof_b != "deny"
        || guard_b != "deny"
        || guard_m.is_empty()
    {
        bail!(
            "kiro startup authorization probe failed: positive={positive}, structural={structural_denied}, ws_config={ws_config_denied}, own_profile={own_profile_denied}, guard={guard_denied}"
        );
    }

    Ok(KiroAuthorizationProbeReport {
        ok: true,
        positive_behavior: pos_b.to_owned(),
        structural_deny_message: struct_m.to_owned(),
        config_fence_deny_message: cfg_m.to_owned(),
        guard_deny_message: guard_m.to_owned(),
    })
}
