//! Kiro configuration-integrity gate at launch, resume, and turn boundaries.
//!
//! Enforces the five-part pre-brief verification contract approved for Kiro
//! 3.8.1 / KAS 0.66.145:
//! 1. SHA-256 digests of every driver-rendered file (`agents/boss-worker.json`,
//!    `settings/cli.json`, `kiro-exec.py`, `kiro-hook.py`, `kiro-integrity-check.py`,
//!    and optional `steering/boss-worker-rules.md`), plus profile/hook policy checks
//!    refusing any hook able to allow early.
//! 2. On-disk scope inventory across every location Kiro reads (`KIRO_HOME`,
//!    workspace `.kiro/` / `.agents/skills/` / `.amazonq/`, scoped `$HOME`,
//!    administration-managed settings and macOS managed preferences), allowing
//!    repository instruction files (`AGENTS.md`, `CLAUDE.md`) on disk and engine
//!    `.kiro/.gitignore` (`*\n`), and refusing any legacy secret store copied into
//!    `KIRO_HOME`.
//! 3. `KIRO_DUMP_CONFIGURATION` merged-view verification (`<dump_dir>/<session>/*.json`,
//!    admitting workspace-layer `steering` resources only for repo-tracked `AGENTS.md`
//!    files at the root or nested directories that resolve inside the workspace)
//!    plus `kiro.log` (same-major CLI/KAS versions at or above their qualified floors,
//!    `KIRO_HOME` persistence, no `agent.userConfigDir.ignored`) and launcher auto-update suppression log.
//! 4. In-session `/effort <level>` when `expected_effort` is present, and
//!    `<KIRO_HOME>/sessions/<ws>/<session>/session.json` (`_meta.kiro.modeId ==
//!    "boss-worker"`, `modelId`, `effortLevel`, `rootPaths`). Amazon Ergo
//!    records effort as unsupported: no `/effort` is sent, and a rung in
//!    `session.json` is a mismatch rather than a fabricated expected level.
//! 5. Pre-brief held check line blocked by `boss-UserPromptSubmit` with exit code 2
//!    (`ContextualHookInvoked`, zero `turn_start` records before brief delivery),
//!    followed by `SessionStart` confirmation inside the first real turn.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail};
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::environment::{
    ADMITTED_KAS_VERSION, ADMITTED_KIRO_CLI_VERSION, KiroBinaryIdentity, verify_kas_version_in_log,
};
use super::home::{BOSS_WORKER_RULES_FILENAME, KiroRuntimeState, check_private_entry, check_private_tree};
use super::native_admission::NativeAdmission;
use super::profile::{
    AGENT_PROFILE_NAME, KiroWorkerPosture, command_can_allow_early, parse_and_validate_agent_profile_with_permission,
    validate_cli_settings_json,
};
use super::turn_boundary::{TurnLedger, is_parent_record, record_key};
use crate::{SettingsLogCheck, WorkerKind};

pub const HOOK_SCRIPT_FILENAME: &str = "kiro-hook.py";
pub const PERMISSION_ADAPTER_FILENAME: &str = "kiro-permission-adapter.py";
pub const AUTH_POLICY_FILENAME: &str = "kiro-auth-policy.json";
pub const FORWARDER_BINARY_FILENAME: &str = "boss-event";
pub const INTEGRITY_CHECK_SCRIPT_FILENAME: &str = "kiro-integrity-check.py";
pub const INTEGRITY_MANIFEST_FILENAME: &str = "kiro-integrity-manifest.json";
pub const PRE_BRIEF_GATE_FILENAME: &str = "pre-brief-gate.json";
pub const BOUND_SESSION_FILENAME: &str = "bound-session.json";
pub const HANDSHAKE_ATTESTATION_FILENAME: &str = "kiro-handshake-attestation.json";
pub const SESSION_START_ATTESTATION_FILENAME: &str = "kiro-session-start-attestation.json";

/// Screen notice Kiro prints when `UserPromptSubmit` exits 2 on the check line.
pub const HANDSHAKE_BLOCKED_SCREEN_TEXT: &str = "A UserPromptSubmit hook blocked this prompt";

/// Default macOS system-wide Kiro managed-settings file (not moved by `KIRO_HOME`).
pub const SYSTEM_MANAGED_SETTINGS_PATH: &str = "/Library/Application Support/Kiro/managed-settings.json";

/// Default macOS managed preferences directory checked for `dev.kiro.cli` / `dev.kiro.desktop`.
pub const SYSTEM_MANAGED_PREFS_DIR: &str = "/Library/Managed Preferences";

/// Allowed `kiro-service` setting KRN prefixes observed on CLI 3.8.1 / KAS 0.66.145.
pub const ALLOWED_SERVICE_SETTING_PREFIXES: &[&str] = &[
    "krn:::setting/validation",
    "krn:::setting/cloudMemory",
    "krn:::setting/modelFallback/",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KiroHookForwarderSpec {
    pub boss_event_path: PathBuf,
    pub events_socket_path: PathBuf,
    pub run_id: String,
    pub lease_id: String,
    pub workspace_path: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct KiroIntegrityManifest {
    pub run_id: String,
    pub posture: KiroWorkerPosture,
    pub workspace_path: PathBuf,
    pub workspace_key: String,
    pub kiro_home: PathBuf,
    pub process_home: PathBuf,
    pub control_dir: PathBuf,
    pub dump_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub managed_settings_path: PathBuf,
    pub managed_prefs_dir: PathBuf,
    pub handshake_token: String,
    pub expected_model: String,
    pub expected_effort: Option<String>,
    pub resume_session_id: Option<String>,
    pub baseline_turn_starts: usize,
    #[serde(default)]
    #[builder(default)]
    pub baseline_admitted_turns: usize,
    pub binary_identity: KiroBinaryIdentity,
    pub cli_version_floor: String,
    pub kas_version_floor: String,
    pub digests: BTreeMap<String, PathDigestEntry>,
    pub rules_file: PathBuf,
    pub rules_sha256: Option<String>,
    /// Canonical durable sessions directory `$KIRO_HOME/sessions` must target.
    pub durable_sessions_dir: PathBuf,
    #[serde(default)]
    pub workspace_agents_identity: Option<super::workspace::WorkspaceDirectories>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathDigestEntry {
    pub path: PathBuf,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandshakeAttestation {
    pub session_id: String,
    pub cwd: String,
    pub hook_event_name: String,
    pub blocked: bool,
    pub at_unix_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStartAttestation {
    pub session_id: String,
    pub cwd: String,
    pub hook_event_name: String,
    pub at_unix_ms: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundSessionRecord {
    pub session_id: String,
    pub workspace_key: String,
}

/// Compute Kiro's 16-hex-character `<workspace-key>` (`sha256(sorted_paths.join("\0"))[..16]`).
pub fn workspace_root_key(workspace_paths: &[PathBuf]) -> String {
    let mut normalized: Vec<String> = workspace_paths
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()).display().to_string())
        .collect();
    normalized.sort();
    let joined = normalized.join("\0");
    let full = sha256_hex_prefixed(joined.as_bytes());
    let hex = full.strip_prefix("sha256:").unwrap_or(&full);
    hex[..16].to_owned()
}

pub fn handshake_token_for_run(run_id: &str) -> String {
    let input = format!("boss-kiro-handshake:{run_id}");
    let full = sha256_hex_prefixed(input.as_bytes());
    let hex = full.strip_prefix("sha256:").unwrap_or(&full);
    format!("boss-kiro-integrity-check-{}", &hex[..16])
}

pub fn hash_private_file(path: &Path) -> anyhow::Result<String> {
    check_private_entry(path)?;
    let bytes = fs::read(path).with_context(|| format!("hashing rendered Kiro file {}", path.display()))?;
    Ok(sha256_hex_prefixed(&bytes))
}

/// Render `<control_dir>/kiro-hook.py`.
///
/// `UserPromptSubmit` blocks the integrity check line and consumes an exact,
/// one-shot Boss prompt permit for real turns. Prompt text is never written to
/// this hook's state or logs. Tool authorization uses the attested Boss adapter.
pub fn render_hook_script(
    control_dir: &Path,
    handshake_token: &str,
    forwarder: Option<&KiroHookForwarderSpec>,
) -> String {
    let config_json = serde_json::to_string(&json!({
        "control_dir": control_dir,
        "handshake_token": handshake_token,
        "handshake_attestation": control_dir.join(HANDSHAKE_ATTESTATION_FILENAME),
        "session_start_attestation": control_dir.join(SESSION_START_ATTESTATION_FILENAME),
        "forwarder": forwarder,
    }))
    .expect("hook script configuration is serializable");

    format!(
        r#"#!/usr/bin/env python3
"""Boss lifecycle hook handler for Kiro V3. Never logs prompt text."""

import json
import fcntl
import hashlib
import re
import os
from pathlib import Path
import subprocess
import sys
import time

CONFIG = json.loads({config_literal})


def write_private_json(target: Path, obj: dict) -> None:
    tmp = target.with_name(target.name + f".tmp-{{os.getpid()}}")
    data = (json.dumps(obj, indent=2) + "\n").encode("utf-8")
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    try:
        os.fchmod(fd, 0o600)
        os.write(fd, data)
    finally:
        os.close(fd)
    os.replace(tmp, target)


def record_rejection(control: Path, reason: str) -> None:
    """Best effort: keep why a prompt was refused where the launcher looks."""
    try:
        write_private_json(control / "prompt-rejection.json", {{"reason": reason[:1024]}})
    except Exception:
        pass


def forward_to_boss_event(raw_bytes: bytes) -> None:
    fwd = CONFIG.get("forwarder")
    if not fwd:
        return
    binary = fwd.get("boss_event_path")
    if not binary or not os.path.isfile(binary):
        return
    env = dict(os.environ)
    env["BOSS_EVENTS_SOCKET"] = fwd["events_socket_path"]
    env["BOSS_RUN_ID"] = fwd["run_id"]
    env["BOSS_LEASE_ID"] = fwd["lease_id"]
    env["BOSS_WORKSPACE"] = fwd["workspace_path"]
    try:
        subprocess.run(
            [binary],
            input=raw_bytes,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=env,
            timeout=12,
            check=False,
        )
    except Exception:
        pass


def main() -> int:
    event = sys.argv[1] if len(sys.argv) > 1 else ""
    raw_bytes = sys.stdin.buffer.read()
    payload = json.loads(raw_bytes.decode("utf-8")) if raw_bytes.strip() else {{}}
    session_id = payload.get("session_id") or os.environ.get("KIRO_SESSION_ID") or ""
    cwd = payload.get("cwd") or ""

    if event == "UserPromptSubmit":
        prompt_value = payload.get("prompt")
        if isinstance(prompt_value, str) and prompt_value.strip() == CONFIG["handshake_token"]:
            write_private_json(
                Path(CONFIG["handshake_attestation"]),
                {{
                    "session_id": session_id,
                    "cwd": cwd,
                    "hook_event_name": "UserPromptSubmit",
                    "blocked": True,
                    "at_unix_ms": int(time.time() * 1000),
                }},
            )
            sys.stderr.write("boss configuration-integrity check line held\n")
            sys.stderr.flush()
            return 2
        # Engine messages consume an exact one-shot permit. Other plain pane
        # input is human steering and cannot consume an engine reservation.
        # The admission is durable before returning, so cancellation also waits
        # for a turn that passed this hook but has not written turn_start yet.
        # A rejection is recorded (without prompt text) so the launcher and
        # engine can report why the prompt was refused.
        control = Path(CONFIG["control_dir"])
        try:
            lock_fd = os.open(control / "input-admission.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
            with os.fdopen(lock_fd, "r+") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                with os.fdopen(os.open(control / "bound-session.json", os.O_RDONLY | os.O_NOFOLLOW)) as source:
                    bound = json.load(source)
                path = control / "input-admission.json"
                with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW)) as source:
                    state = json.load(source)
                received = str(prompt_value or "").strip()
                digest = "sha256:" + hashlib.sha256(received.encode()).hexdigest()
                permitted = state.get("permitted")
                engine_input = permitted == digest
                reason = None
                if not session_id or bound.get("session_id") != session_id:
                    reason = "prompt hook session differs from the bound parent"
                elif state.get("stopped") or state.get("interrupting"):
                    reason = "prompt admission is closed"
                elif not engine_input and state["admitted"] == 0:
                    reason = (
                        "prompt digest was not admitted at a confirmed turn boundary"
                        f" (received {{len(received)}} chars, {{digest[:23]}}; admitted {{str(permitted)[:23]}})"
                    )
                # Leading bracketed lowercase identifiers are reserved for
                # engine control messages, including future marker names.
                # Plain text has no provenance: humans may retype it freely.
                elif not engine_input and re.match(r"^\s*\[[a-z][a-z0-9-]*\]", received):
                    reason = "prompt digest was not admitted at a confirmed turn boundary"
                if reason:
                    record_rejection(control, reason)
                    sys.stderr.write(reason + "\n")
                    return 2
                ws_key = str(bound.get("workspace_key") or "")
                msg_offset = 0
                if (
                    ws_key
                    and "/" not in ws_key
                    and ws_key not in (".", "..")
                    and "/" not in session_id
                    and session_id not in (".", "..")
                ):
                    kiro_home = Path(os.environ.get("KIRO_HOME") or (control.parent / "kiro-home"))
                    messages = kiro_home / "sessions" / ws_key / session_id / "messages.jsonl"
                    try:
                        if messages.is_file():
                            msg_offset = messages.stat().st_size
                    except OSError:
                        msg_offset = 0
                prev_admitted = int(state.get("admitted") or 0)
                if engine_input:
                    state["permitted"] = None
                state["admitted"] = prev_admitted + 1
                offsets = state.get("admitted_at_bytes")
                if not isinstance(offsets, list):
                    offsets = []
                while len(offsets) < prev_admitted:
                    offsets.append(0)
                offsets.append(msg_offset)
                state["admitted_at_bytes"] = offsets
                write_private_json(path, state)
        except Exception as error:
            reason = "Boss prompt admission failed: " + type(error).__name__ + ": " + str(error)
            record_rejection(control, reason)
            sys.stderr.write(reason + "\n")
            return 2
        forward_to_boss_event(json.dumps(payload).encode())
        return 0

    if event == "SessionStart":
        with os.fdopen(os.open(Path(CONFIG["control_dir"]) / "bound-session.json", os.O_RDONLY | os.O_NOFOLLOW)) as source:
            bound = json.load(source)
        if not session_id or bound.get("session_id") != session_id:
            return 0
        write_private_json(
            Path(CONFIG["session_start_attestation"]),
            {{
                "session_id": session_id,
                "cwd": cwd,
                "hook_event_name": "SessionStart",
                "at_unix_ms": int(time.time() * 1000),
            }},
        )
        forward_to_boss_event(raw_bytes)
        return 0

    forward_to_boss_event(raw_bytes)
    return 0


if __name__ == "__main__":
    sys.exit(main())
"#,
        config_literal = serde_json::to_string(&config_json).expect("string literal serializable")
    )
}

#[derive(Debug, Clone, bon::Builder)]
pub struct KiroIntegrityArtifactsInput<'a> {
    pub run_id: &'a str,
    pub worker_kind: WorkerKind,
    pub workspace_path: &'a Path,
    pub kiro_home: &'a Path,
    pub process_home: &'a Path,
    pub control_dir: &'a Path,
    pub dump_dir: &'a Path,
    pub tmp_dir: &'a Path,
    pub binary_identity: &'a KiroBinaryIdentity,
    pub handshake_token: &'a str,
    pub expected_model: &'a str,
    pub expected_effort: Option<&'a str>,
    pub resume_session_id: Option<&'a str>,
    pub workspace_agents_identity: Option<super::workspace::WorkspaceDirectories>,
    #[builder(default)]
    pub boundary_control: crate::BoundaryControlOptions,
}

pub fn write_integrity_artifacts(input: &KiroIntegrityArtifactsInput<'_>) -> anyhow::Result<KiroIntegrityManifest> {
    let workspace_abs = fs::canonicalize(input.workspace_path).unwrap_or_else(|_| input.workspace_path.to_path_buf());
    let ws_key = workspace_root_key(std::slice::from_ref(&workspace_abs));

    let profile_path = input
        .kiro_home
        .join("agents")
        .join(format!("{AGENT_PROFILE_NAME}.json"));
    let cli_settings_path = input.kiro_home.join("settings/cli.json");
    let exec_script_path = input.control_dir.join("kiro-exec.py");
    let hook_script_path = input.control_dir.join(HOOK_SCRIPT_FILENAME);
    let check_script_path = input.control_dir.join(INTEGRITY_CHECK_SCRIPT_FILENAME);

    let mut digests = BTreeMap::new();
    for (name, path) in [
        ("agent_profile", profile_path),
        ("cli_settings", cli_settings_path),
        ("exec_wrapper", exec_script_path),
        ("hook_script", hook_script_path),
        ("integrity_check_script", check_script_path.clone()),
    ] {
        let sha256 = hash_private_file(&path)?;
        digests.insert(name.to_owned(), PathDigestEntry { path, sha256 });
    }

    let adapter_path = input.control_dir.join(PERMISSION_ADAPTER_FILENAME);
    let policy_path = input.control_dir.join(AUTH_POLICY_FILENAME);
    let forwarder_path = input.control_dir.join(FORWARDER_BINARY_FILENAME);
    if adapter_path.exists() || policy_path.exists() || forwarder_path.exists() {
        for (name, path) in [
            ("permission_adapter", adapter_path),
            ("auth_policy", policy_path),
            ("forwarder", forwarder_path),
        ] {
            let sha256 = hash_private_file(&path)?;
            digests.insert(name.to_owned(), PathDigestEntry { path, sha256 });
        }
    }

    let rules_file = input.kiro_home.join("steering").join(BOSS_WORKER_RULES_FILENAME);
    let rules_sha256 = if rules_file.exists() {
        Some(hash_private_file(&rules_file)?)
    } else {
        None
    };

    let baseline = if let Some(resume_id) = input.resume_session_id {
        session_turn_baseline(input.kiro_home, input.control_dir, resume_id, input.boundary_control)?
    } else {
        SessionTurnBaseline::default()
    };

    let manifest = KiroIntegrityManifest::builder()
        .cli_version_floor(ADMITTED_KIRO_CLI_VERSION)
        .kas_version_floor(ADMITTED_KAS_VERSION)
        .run_id(input.run_id)
        .posture(KiroWorkerPosture::for_kind(input.worker_kind))
        .workspace_path(workspace_abs)
        .workspace_key(ws_key)
        .maybe_workspace_agents_identity(input.workspace_agents_identity.clone())
        .kiro_home(input.kiro_home.to_path_buf())
        .process_home(input.process_home.to_path_buf())
        .control_dir(input.control_dir.to_path_buf())
        .dump_dir(input.dump_dir.to_path_buf())
        .tmp_dir(input.tmp_dir.to_path_buf())
        .managed_settings_path(PathBuf::from(SYSTEM_MANAGED_SETTINGS_PATH))
        .managed_prefs_dir(PathBuf::from(SYSTEM_MANAGED_PREFS_DIR))
        .handshake_token(input.handshake_token)
        .expected_model(input.expected_model)
        .maybe_expected_effort(input.expected_effort.map(str::to_owned))
        .maybe_resume_session_id(input.resume_session_id.map(str::to_owned))
        .baseline_turn_starts(baseline.turn_starts)
        .baseline_admitted_turns(baseline.admitted_turns)
        .binary_identity(input.binary_identity.clone())
        .digests(digests)
        .rules_file(rules_file)
        .maybe_rules_sha256(rules_sha256)
        .durable_sessions_dir({
            let destination = crate::transcript_store::durable_sessions_dir(
                &crate::transcript_store::transcript_store_root()?,
                super::TRANSCRIPT_DRIVER_SLUG,
                input.run_id,
            )?;
            fs::canonicalize(&destination).unwrap_or(destination)
        })
        .build();

    let manifest_path = input.control_dir.join(INTEGRITY_MANIFEST_FILENAME);
    check_private_entry(&manifest_path)?;
    crate::initial_prompt::write_private(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)?;

    write_pre_brief_gate_config(input.control_dir, &check_script_path, &manifest_path, &manifest)?;
    Ok(manifest)
}

/// Seal spawn parameters without changing any rendered configuration digest.
/// Shared setup attests trusted worker rules separately after rendering them;
/// this also supports rules staged after spawn planning.
pub fn seal_manifest_for_spawn(
    control_dir: &Path,
    expected_model: &str,
    expected_effort: Option<&str>,
    resume_session_id: Option<&str>,
    options: crate::BoundaryControlOptions,
) -> anyhow::Result<KiroIntegrityManifest> {
    let manifest_path = control_dir.join(INTEGRITY_MANIFEST_FILENAME);
    let mut manifest = read_manifest(&manifest_path)?;
    verify_digests_and_profile(&manifest)?;

    manifest.expected_model = expected_model.to_owned();
    manifest.expected_effort = expected_effort.map(str::to_owned);
    manifest.resume_session_id = resume_session_id.map(str::to_owned);
    let baseline = if let Some(resume_id) = resume_session_id {
        session_turn_baseline(&manifest.kiro_home, control_dir, resume_id, options)?
    } else {
        SessionTurnBaseline::default()
    };
    manifest.baseline_turn_starts = baseline.turn_starts;
    manifest.baseline_admitted_turns = baseline.admitted_turns;
    // Remove any stale attestations from a prior launch before the new pane starts.
    for stale in [
        BOUND_SESSION_FILENAME,
        HANDSHAKE_ATTESTATION_FILENAME,
        SESSION_START_ATTESTATION_FILENAME,
    ] {
        // Resume identity survives an interrupted launch and engine restart.
        if stale == BOUND_SESSION_FILENAME && resume_session_id.is_some() {
            continue;
        }
        let p = control_dir.join(stale);
        if p.exists() {
            fs::remove_file(&p)?;
        }
    }

    check_private_entry(&manifest_path)?;
    crate::initial_prompt::write_private(&manifest_path, &serde_json::to_vec_pretty(&manifest)?)?;
    let check_script_path = control_dir.join(INTEGRITY_CHECK_SCRIPT_FILENAME);
    write_pre_brief_gate_config(control_dir, &check_script_path, &manifest_path, &manifest)?;
    Ok(manifest)
}

/// Called only by trusted shared setup after rendering worker rules, including
/// when setup runs after the spawn plan was constructed.
pub fn attest_worker_rules(control_dir: &Path) -> anyhow::Result<()> {
    let path = control_dir.join(INTEGRITY_MANIFEST_FILENAME);
    let mut manifest = read_manifest(&path)?;
    let digest = hash_private_file(&manifest.rules_file)?;
    if manifest.rules_sha256.is_none() {
        manifest.rules_sha256 = Some(digest);
    }
    verify_digests_and_profile(&manifest)?;
    crate::initial_prompt::write_private(&path, &serde_json::to_vec_pretty(&manifest)?)
}

fn write_pre_brief_gate_config(
    control_dir: &Path,
    check_script_path: &Path,
    manifest_path: &Path,
    manifest: &KiroIntegrityManifest,
) -> anyhow::Result<()> {
    let mut setup_commands = Vec::new();
    if let Some(effort) = &manifest.expected_effort {
        setup_commands.push(json!({
            "text": format!("/effort {effort}"),
            "expect_screen": format!("Effort set to {effort}"),
        }));
    }
    let gate_json = json!({
        "setup_commands": setup_commands,
        "pre_check_argv": [
            "python3",
            "-I",
            check_script_path,
            "--phase",
            "pre-handshake",
            manifest_path,
        ],
        "runtime_check_argv": [
            "python3", "-I", check_script_path, "--phase", "first-turn", manifest_path,
        ],
        "handshake_prompt": manifest.handshake_token,
        "handshake_blocked_screen": HANDSHAKE_BLOCKED_SCREEN_TEXT,
        "post_check_argv": [
            "python3",
            "-I",
            check_script_path,
            "--phase",
            "post-handshake",
            manifest_path,
        ],
    });
    let gate_path = control_dir.join(PRE_BRIEF_GATE_FILENAME);
    check_private_entry(&gate_path)?;
    crate::initial_prompt::write_private(&gate_path, &serde_json::to_vec_pretty(&gate_json)?)
}

pub fn read_manifest(manifest_path: &Path) -> anyhow::Result<KiroIntegrityManifest> {
    check_private_entry(manifest_path)?;
    let raw = fs::read_to_string(manifest_path)
        .with_context(|| format!("reading Kiro integrity manifest {}", manifest_path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parsing Kiro integrity manifest {}", manifest_path.display()))
}

#[derive(Default)]
struct SessionTurnBaseline {
    turn_starts: usize,
    admitted_turns: usize,
}

fn session_turn_baseline(
    kiro_home: &Path,
    control_dir: &Path,
    session_id: &str,
    options: crate::BoundaryControlOptions,
) -> anyhow::Result<SessionTurnBaseline> {
    let Ok(sessions_dir) = fs::read_dir(kiro_home.join("sessions")) else {
        return Ok(SessionTurnBaseline::default());
    };
    for ws_entry in sessions_dir.flatten() {
        let messages = ws_entry.path().join(session_id).join("messages.jsonl");
        if let Ok(bytes) = fs::read(&messages) {
            let refused = TurnLedger::credit_refusals_in_dir(control_dir);
            let mut ledger = TurnLedger::default();
            let mut admission = NativeAdmission::default();
            let mut seen = BTreeSet::new();
            let mut turn_starts = 0usize;
            let mut offset = 0u64;
            for raw_line in bytes.split_inclusive(|&b| b == b'\n') {
                let line_offset = offset;
                offset += raw_line.len() as u64;
                let Ok(raw) = serde_json::from_slice::<Value>(raw_line) else {
                    continue;
                };
                if raw.get("payload").and_then(|p| p.get("type")).and_then(|t| t.as_str()) == Some("turn_start") {
                    turn_starts += 1;
                }
                if is_parent_record(&raw, session_id) && seen.insert(record_key(&raw)) {
                    let payload = &raw["payload"];
                    ledger.apply_refused_turns(&refused);
                    let active_before = ledger.active.is_some();
                    let boundary = ledger.observe(payload)?;
                    admission.observe_at(
                        payload,
                        boundary && payload["type"] == "turn_start",
                        active_before,
                        line_offset,
                    );
                }
            }
            ledger.apply_refused_turns(&refused);
            let turns = ledger.turns.len() as u64;
            if !options.kiro_probe_delivery {
                return Ok(SessionTurnBaseline {
                    turn_starts,
                    // Resume ignores the live attribution switch: self-started
                    // turns and blank cancellation records never consumed admission.
                    admitted_turns: admission.admitted_turns(turns) as usize,
                });
            }
            let transcript_attributed =
                turns.saturating_sub(admission.self_started_with_completed) + admission.steered_admissions;
            let admitted_turns = super::pending_input::inspect(control_dir, |state| {
                if state.admitted > 0 && !state.admitted_at_bytes.is_empty() {
                    Ok(admission.consumed_admissions(state.admitted, &state.admitted_at_bytes) as usize)
                } else {
                    Ok(transcript_attributed as usize)
                }
            })
            .unwrap_or(transcript_attributed as usize);
            return Ok(SessionTurnBaseline {
                turn_starts,
                admitted_turns,
            });
        }
    }
    Ok(SessionTurnBaseline::default())
}

// ---------------------------------------------------------------------------
// 1. Digest & rendered-profile verification
// ---------------------------------------------------------------------------

pub fn verify_digests_and_profile(manifest: &KiroIntegrityManifest) -> anyhow::Result<()> {
    for (name, entry) in &manifest.digests {
        let observed = hash_private_file(&entry.path).with_context(|| {
            format!(
                "kiro configuration integrity mismatch: rendered artifact `{name}` ({}) missing or unreadable",
                entry.path.display()
            )
        })?;
        if observed != entry.sha256 {
            bail!(
                "kiro configuration integrity mismatch: digest drift in rendered artifact `{name}` ({}): expected {}, observed {observed}",
                entry.path.display(),
                entry.sha256
            );
        }
    }

    match (&manifest.rules_sha256, manifest.rules_file.exists()) {
        (Some(expected), true) => {
            let observed = hash_private_file(&manifest.rules_file)?;
            if &observed != expected {
                bail!(
                    "kiro configuration integrity mismatch: digest drift in Boss worker rules ({}): expected {expected}, observed {observed}",
                    manifest.rules_file.display()
                );
            }
        }
        (Some(_), false) => {
            bail!(
                "kiro configuration integrity mismatch: Boss worker rules file {} disappeared",
                manifest.rules_file.display()
            );
        }
        (None, true) => {
            bail!(
                "kiro configuration integrity mismatch: unattested steering file {} appeared in KIRO_HOME",
                manifest.rules_file.display()
            );
        }
        (None, false) => {}
    }

    let profile_entry = manifest
        .digests
        .get("agent_profile")
        .context("kiro integrity manifest missing agent_profile entry")?;
    let hook_entry = manifest
        .digests
        .get("hook_script")
        .context("kiro integrity manifest missing hook_script entry")?;
    let profile_raw = fs::read_to_string(&profile_entry.path)?;

    let expected_perm_cmd = if let Some(policy_entry) = manifest.digests.get("auth_policy") {
        for exec_key in ["permission_adapter", "forwarder"] {
            let exec_entry = manifest
                .digests
                .get(exec_key)
                .with_context(|| format!("kiro integrity manifest missing {exec_key} entry"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let meta = fs::metadata(&exec_entry.path)?;
                if meta.permissions().mode() & 0o111 == 0 {
                    bail!(
                        "kiro configuration integrity mismatch: `{exec_key}` ({}) is not executable",
                        exec_entry.path.display()
                    );
                }
            }
        }
        let policy_val: Value = serde_json::from_str(&fs::read_to_string(&policy_entry.path)?)
            .context("parsing kiro authorization policy")?;
        let cmd = policy_val
            .get("permission_command")
            .and_then(|v| v.as_str())
            .context("kiro authorization policy missing permission_command")?
            .to_owned();
        Some(cmd)
    } else {
        None
    };

    let parsed = parse_and_validate_agent_profile_with_permission(
        &profile_raw,
        Some(&hook_entry.path),
        expected_perm_cmd.as_deref(),
    )?;
    if expected_perm_cmd.is_none() && parsed.permissions.rules.iter().any(|r| r.effect == "ask") {
        bail!(
            "kiro configuration integrity mismatch: agent profile sets ask capabilities without an attested permission_adapter/auth_policy"
        );
    }

    let cli_entry = manifest
        .digests
        .get("cli_settings")
        .context("kiro integrity manifest missing cli_settings entry")?;
    let cli_raw = fs::read_to_string(&cli_entry.path)?;
    validate_cli_settings_json(&cli_raw)?;

    Ok(())
}

// ---------------------------------------------------------------------------
// 2. On-disk scope inventory
// ---------------------------------------------------------------------------

/// Check workspace scopes (`.kiro/**`, `.agents/skills/**`, `.amazonq/**`),
/// allowing root repository instruction files (`AGENTS.md`, `CLAUDE.md`) and
/// the engine's own `.kiro/.gitignore` (`*\n`).
pub fn verify_workspace_scopes(workspace: &Path) -> anyhow::Result<()> {
    verify_workspace_scopes_with_ownership(workspace, super::workspace::owned_agents(workspace)?.as_ref())
}

pub(super) fn verify_workspace_scopes_with_ownership(
    workspace: &Path,
    owned: Option<&super::workspace::WorkspaceDirectories>,
) -> anyhow::Result<()> {
    let dot_kiro = workspace.join(".kiro");
    if fs::symlink_metadata(&dot_kiro).is_ok() {
        let meta = fs::symlink_metadata(&dot_kiro)?;
        if meta.file_type().is_symlink() {
            bail!(
                "kiro configuration integrity mismatch (scope=workspace): {} is a symlink",
                dot_kiro.display()
            );
        }
        if meta.is_file() {
            bail!(
                "kiro configuration integrity mismatch (scope=workspace): unexpected file {}",
                dot_kiro.display()
            );
        }
        verify_workspace_dot_kiro_dir(
            &dot_kiro,
            &dot_kiro,
            owned
                .filter(|dirs| dirs.root.matches(&dot_kiro))
                .map(|dirs| &dirs.agents),
        )?;
    }

    let agents_skills = workspace.join(".agents/skills");
    if fs::symlink_metadata(&agents_skills).is_ok() {
        refuse_any_entries_in_scope(&agents_skills, "workspace (.agents/skills)")?;
    }

    let dot_amazonq = workspace.join(".amazonq");
    if fs::symlink_metadata(&dot_amazonq).is_ok() {
        refuse_any_entries_in_scope(&dot_amazonq, "workspace (.amazonq)")?;
    }
    Ok(())
}

fn verify_workspace_dot_kiro_dir(
    root_dot_kiro: &Path,
    current: &Path,
    owned_agents: Option<&super::workspace::DirectoryIdentity>,
) -> anyhow::Result<()> {
    for entry in fs::read_dir(current)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            bail!(
                "kiro configuration integrity mismatch (scope=workspace): foreign symlink {}",
                path.display()
            );
        }
        if path == root_dot_kiro.join(".gitignore") && meta.is_file() {
            let content = fs::read_to_string(&path).unwrap_or_default();
            if content == "*\n" {
                continue;
            }
        }
        if meta.is_dir() {
            verify_workspace_dot_kiro_dir(root_dot_kiro, &path, owned_agents)?;
            if path == root_dot_kiro.join("agents") && owned_agents.is_some_and(|identity| identity.matches(&path)) {
                continue;
            }
            // Empty directories still need an external Boss ownership receipt.
            // Never infer ownership from a directory name or the gitignore.
            bail!(
                "kiro configuration integrity mismatch (scope=workspace): foreign workspace Kiro directory {}",
                path.display()
            );
        }
        if path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Ok(text) = fs::read_to_string(&path)
            && command_can_allow_early(&text)
        {
            bail!(
                "kiro configuration integrity mismatch (scope=workspace): foreign hook {} is able to allow early",
                path.display()
            );
        }
        bail!(
            "kiro configuration integrity mismatch (scope=workspace): foreign workspace Kiro configuration file {}",
            path.display()
        );
    }
    Ok(())
}

fn refuse_any_entries_in_scope(dir: &Path, scope_label: &str) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || meta.is_file() {
        bail!(
            "kiro configuration integrity mismatch (scope={scope_label}): unexpected entry {}",
            dir.display()
        );
    }
    if let Some(entry) = fs::read_dir(dir)?.next() {
        let entry = entry?;
        let path = entry.path();
        if path.is_file()
            && let Ok(text) = fs::read_to_string(&path)
            && command_can_allow_early(&text)
        {
            bail!(
                "kiro configuration integrity mismatch (scope={scope_label}): foreign hook {} is able to allow early",
                path.display()
            );
        }
        bail!(
            "kiro configuration integrity mismatch (scope={scope_label}): foreign content {}",
            path.display()
        );
    }
    Ok(())
}

pub fn verify_on_disk_scopes(manifest: &KiroIntegrityManifest) -> anyhow::Result<()> {
    check_private_tree(&manifest.kiro_home, &manifest.run_id)?;
    check_private_tree(&manifest.control_dir, &manifest.run_id)?;

    // 1. Workspace scopes (repository root AGENTS.md / CLAUDE.md stay allowed).
    verify_workspace_scopes_with_ownership(&manifest.workspace_path, manifest.workspace_agents_identity.as_ref())?;

    // 2. Scoped process HOME non-relocated user paths (`~/.kiro`, `~/.agents/skills`).
    for (rel, label) in [
        (".kiro", "process-home (~/.kiro)"),
        (".agents/skills", "process-home (~/.agents/skills)"),
    ] {
        let candidate = manifest.process_home.join(rel);
        if fs::symlink_metadata(&candidate).is_ok() {
            refuse_any_entries_in_scope(&candidate, label)?;
        }
    }

    // 3. Administration-managed settings and macOS managed preferences.
    if fs::symlink_metadata(&manifest.managed_settings_path).is_ok() {
        bail!(
            "kiro configuration integrity mismatch (scope=machine): administration-managed settings file {} is present",
            manifest.managed_settings_path.display()
        );
    }
    for domain in ["dev.kiro.cli.plist", "dev.kiro.desktop.plist"] {
        let plist = manifest.managed_prefs_dir.join(domain);
        if fs::symlink_metadata(&plist).is_ok() {
            bail!(
                "kiro configuration integrity mismatch (scope=machine): macOS managed preference {} is present",
                plist.display()
            );
        }
    }

    // 4. Private KIRO_HOME scopes & legacy secret-store check.
    verify_kiro_home_contents(manifest)?;
    Ok(())
}

fn verify_kiro_home_contents(manifest: &KiroIntegrityManifest) -> anyhow::Result<()> {
    let kiro_home = &manifest.kiro_home;

    // Refuse any legacy secret store copied into KIRO_HOME ("copied the legacy secret store into KIRO_HOME").
    check_no_secret_store_in_dir(kiro_home)?;

    // Forbidden user-local directories under KIRO_HOME: hooks, workspace-roots (per-workspace permissions!),
    // skills, powers, enterprise-management, cloud-cache.
    for (subdir, scope) in [
        ("hooks", "user-local hooks"),
        ("workspace-roots", "user-local per-workspace permissions"),
        ("skills", "user-local skills"),
        ("powers", "user-local powers"),
        ("enterprise-management", "organization enterprise-management"),
        ("cloud-cache", "cloud configuration cache"),
    ] {
        let path = kiro_home.join(subdir);
        if fs::symlink_metadata(&path).is_ok() {
            refuse_recursive_files(&path, scope)?;
        }
    }

    // `<KIRO_HOME>/agents/`: ONLY `boss-worker.json` is allowed.
    let agents_dir = kiro_home.join("agents");
    if agents_dir.is_dir() {
        let expected_agent = format!("{AGENT_PROFILE_NAME}.json");
        for entry in fs::read_dir(&agents_dir)? {
            let entry = entry?;
            if entry.file_name().to_string_lossy() != expected_agent {
                bail!(
                    "kiro configuration integrity mismatch (scope=user-local agents): foreign agent profile {}",
                    entry.path().display()
                );
            }
        }
    }

    // `<KIRO_HOME>/steering/`: ONLY `boss-worker-rules.md` (when attested on manifest) is allowed.
    let steering_dir = kiro_home.join("steering");
    if steering_dir.is_dir() {
        for entry in fs::read_dir(&steering_dir)? {
            let entry = entry?;
            let allow_rules =
                manifest.rules_sha256.is_some() && entry.file_name().to_string_lossy() == BOSS_WORKER_RULES_FILENAME;
            if !allow_rules {
                bail!(
                    "kiro configuration integrity mismatch (scope=user-local steering): foreign steering file {}",
                    entry.path().display()
                );
            }
        }
    }

    // `<KIRO_HOME>/settings/`: ONLY `cli.json` plus Kiro's non-policy UI state (`survey_state.json`, `feed_state.json`).
    // Refuses `mcp.json`, `permissions.json`, `permissions.yaml`, `kiroignore`, or any other file.
    let settings_dir = kiro_home.join("settings");
    if settings_dir.is_dir() {
        for entry in fs::read_dir(&settings_dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if !matches!(name_str.as_ref(), "cli.json" | "survey_state.json" | "feed_state.json") {
                bail!(
                    "kiro configuration integrity mismatch (scope=user-local settings): foreign settings file {}",
                    entry.path().display()
                );
            }
        }
    }

    // `<KIRO_HOME>/identities/<hash>/settings/kiro-agent.json`: Kiro writes `{"migrations": [...]}` on startup;
    // refuse any other keys (such as synced user settings, permissions, or MCP).
    let identities_dir = kiro_home.join("identities");
    if identities_dir.is_dir() {
        for id_entry in fs::read_dir(&identities_dir)? {
            let id_entry = id_entry?;
            let agent_settings = id_entry.path().join("settings/kiro-agent.json");
            if agent_settings.exists() {
                let raw = fs::read_to_string(&agent_settings)?;
                let val: Value = serde_json::from_str(&raw)
                    .with_context(|| format!("parsing Kiro identity settings {}", agent_settings.display()))?;
                let Some(obj) = val.as_object() else {
                    bail!(
                        "kiro configuration integrity mismatch (scope=kiro-agent): {} is not a JSON object",
                        agent_settings.display()
                    );
                };
                for key in obj.keys() {
                    if key != "migrations" {
                        bail!(
                            "kiro configuration integrity mismatch (scope=kiro-agent): unexpected setting key {key:?} in {}",
                            agent_settings.display()
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

fn check_no_secret_store_in_dir(dir: &Path) -> anyhow::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
        if name == "data.sqlite3"
            || name.ends_with(".sqlite3")
            || name.ends_with(".keychain")
            || name.contains("secret")
            || name == "credentials.json"
            || name == "auth.json"
        {
            bail!(
                "kiro configuration integrity mismatch: unexpected credential/secret store {} inside private KIRO_HOME",
                path.display()
            );
        }
        if path.is_dir()
            && !matches!(
                name.as_str(),
                "sessions" | "logs" | "session-index" | "session-relationships" | "session-leases"
            )
        {
            check_no_secret_store_in_dir(&path)?;
        }
    }
    Ok(())
}

fn refuse_recursive_files(path: &Path, scope: &str) -> anyhow::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || meta.is_file() {
        if meta.is_file()
            && let Ok(text) = fs::read_to_string(path)
            && command_can_allow_early(&text)
        {
            bail!(
                "kiro configuration integrity mismatch (scope={scope}): foreign hook {} is able to allow early",
                path.display()
            );
        }
        bail!(
            "kiro configuration integrity mismatch (scope={scope}): foreign file {}",
            path.display()
        );
    }
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        refuse_recursive_files(&entry.path(), scope)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 3. `session.json`, `kiro.log` & `KIRO_DUMP_CONFIGURATION` verification
// ---------------------------------------------------------------------------

/// Inspect `<KIRO_HOME>/sessions/<ws_key>/<session_id>/session.json`.
/// Returns `Ok(None)` when not yet written or `/effort` has not flushed yet.
pub fn verify_session_json(manifest: &KiroIntegrityManifest) -> anyhow::Result<Option<BoundSessionRecord>> {
    let sessions_link = manifest.kiro_home.join("sessions");
    if fs::symlink_metadata(&sessions_link).is_err() {
        return Ok(None);
    }
    let sessions_root = super::home::verified_sessions_dir(&manifest.kiro_home, &manifest.run_id)?;

    let mut found = Vec::new();
    for ws_entry in fs::read_dir(&sessions_root)? {
        let ws_entry = ws_entry?;
        let ws_name = ws_entry.file_name().to_string_lossy().to_string();
        if ws_name == "cli" || !ws_entry.path().is_dir() {
            continue;
        }
        for sess_entry in fs::read_dir(ws_entry.path())? {
            let sess_entry = sess_entry?;
            let sess_name = sess_entry.file_name().to_string_lossy().to_string();
            if sess_name.starts_with('.') {
                continue;
            }
            let session_json = sess_entry.path().join("session.json");
            if fs::symlink_metadata(&session_json).is_ok() {
                check_private_entry(&session_json)?;
                found.push((ws_name.clone(), sess_name, session_json));
            }
        }
    }

    if found.is_empty() {
        return Ok(None);
    }

    let target = if let Some(resume_id) = &manifest.resume_session_id {
        let Some(matched) = found.into_iter().find(|(_, sid, _)| sid == resume_id) else {
            bail!(
                "kiro resume integrity mismatch: expected resumed session {resume_id}, but another session was created instead"
            );
        };
        matched
    } else {
        if found.len() > 1 {
            let ids: Vec<String> = found.into_iter().map(|(_, sid, _)| sid).collect();
            bail!(
                "kiro session integrity mismatch: expected single parent session in fresh KIRO_HOME, found {}",
                ids.join(", ")
            );
        }
        found.into_iter().next().expect("checked non-empty")
    };

    let (ws_key, session_id, session_path) = target;
    let raw = match fs::read_to_string(&session_path) {
        Ok(text) if !text.trim().is_empty() => text,
        _ => return Ok(None),
    };
    let data: Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        // Concurrent atomic write/flush in progress: retry on next poll.
        Err(_) => return Ok(None),
    };

    let mode_id = data
        .get("_meta")
        .and_then(|m| m.get("kiro"))
        .and_then(|k| k.get("modeId"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if mode_id != AGENT_PROFILE_NAME {
        bail!(
            "kiro session integrity mismatch in {}: expected agent modeId {:?}, observed {:?}",
            session_path.display(),
            AGENT_PROFILE_NAME,
            mode_id
        );
    }

    let model_id = data.get("modelId").and_then(|v| v.as_str()).unwrap_or("");
    if model_id != manifest.expected_model {
        bail!(
            "kiro session integrity mismatch in {}: expected modelId {:?}, observed {:?}",
            session_path.display(),
            manifest.expected_model,
            model_id
        );
    }

    if let Some(expected_effort) = &manifest.expected_effort {
        let observed_effort = data.get("effortLevel").and_then(|v| v.as_str()).unwrap_or("");
        if observed_effort != expected_effort {
            // `/effort` may still be flushing to `session.json`; caller bounds total wait.
            return Ok(None);
        }
    } else if manifest.expected_model == super::KIRO_ERGO_MODEL
        && let Some(observed_effort) = data.get("effortLevel").and_then(|v| v.as_str())
    {
        bail!(
            "kiro session integrity mismatch in {}: amazon-ergo offers no effort levels, observed effortLevel {observed_effort:?}",
            session_path.display()
        );
    }

    let expected_ws = fs::canonicalize(&manifest.workspace_path).unwrap_or_else(|_| manifest.workspace_path.clone());
    let root_paths: Vec<PathBuf> = data
        .get("rootPaths")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|p| p.as_str())
                .map(|s| fs::canonicalize(s).unwrap_or_else(|_| PathBuf::from(s)))
                .collect()
        })
        .unwrap_or_default();
    if root_paths != vec![expected_ws.clone()] {
        bail!(
            "kiro session integrity mismatch in {}: expected rootPaths [{}], observed {:?}",
            session_path.display(),
            expected_ws.display(),
            root_paths
        );
    }

    Ok(Some(BoundSessionRecord {
        session_id,
        workspace_key: ws_key,
    }))
}

/// Verify `kiro.log` (same-major CLI/KAS versions at or above their qualified floors,
/// persistence under `KIRO_HOME`, no `agent.userConfigDir.ignored`) and launcher auto-update suppression log.
pub fn verify_kas_and_launcher_logs(manifest: &KiroIntegrityManifest) -> anyhow::Result<bool> {
    let Some(latest_log_path) = super::home::latest_kiro_log(&manifest.kiro_home)? else {
        return Ok(false);
    };

    let log_text = fs::read_to_string(&latest_log_path)?;
    if log_text.contains("agent.userConfigDir.ignored") {
        bail!(
            "kiro configuration integrity mismatch: KAS ignored KIRO_HOME (logged agent.userConfigDir.ignored in {})",
            latest_log_path.display()
        );
    }

    // CLI 3.8.1 / KAS 0.66.145 does not emit `agent.userConfigDir.resolved` at debug or trace.
    // Positive KIRO_HOME binding is verified fail-closed via `Initializing persistence at
    // <KIRO_HOME>/sessions` here plus the active `user-local` agent `readFrom.uri` under
    // `<KIRO_HOME>/agents/boss-worker.json` in `verify_configuration_dump`.
    let Some((_cli, _kas)) = verify_kas_version_in_log(&log_text)? else {
        return Ok(false);
    };

    let expected_sessions =
        fs::canonicalize(manifest.kiro_home.join("sessions")).unwrap_or_else(|_| manifest.kiro_home.join("sessions"));
    let persistence_ok = log_text.lines().any(|line| {
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            return false;
        };
        row["message"]
            .as_str()
            .and_then(|message| message.strip_prefix("Initializing persistence at "))
            .and_then(|path| fs::canonicalize(path).ok())
            .is_some_and(|path| path == expected_sessions)
    });
    if !persistence_ok {
        bail!(
            "kiro configuration integrity mismatch: kiro.log ({}) did not initialize session persistence under private KIRO_HOME",
            latest_log_path.display()
        );
    }

    // Require positive launcher confirmation that auto-updates are disabled.
    let chat_log = manifest.tmp_dir.join("kiro-log/kiro-chat.log");
    if !chat_log.is_file() {
        return Ok(false);
    }
    {
        let chat_text = fs::read_to_string(&chat_log)?;
        if chat_text.contains("Installing update") || chat_text.contains("Downloading update") {
            bail!(
                "kiro configuration integrity mismatch: launcher attempted an automatic update in {}",
                chat_log.display()
            );
        }
        if !chat_text.contains("Auto-install disabled; skipping background update check") {
            return Ok(false);
        }
    }

    Ok(true)
}

const REPO_STEERING_FILENAME: &str = "AGENTS.md";
const FORBIDDEN_REPO_STEERING_ROOTS: &[&str] = &[".kiro", ".agents", ".amazonq", ".git", ".jj"];
const WORKSPACE_VCS_ENUM_TIMEOUT: Duration = Duration::from_secs(15);

/// Parse a Kiro `file://` resource URI into an absolute filesystem path.
///
/// Both verifiers (this one and the in-pane Python verifier) must agree on
/// every input, so the contract is explicit: only `file:` URIs with an empty
/// or `localhost` host are accepted, and any query, fragment, `;` parameter,
/// backslash, NUL (literal or percent-encoded) or `.`/`..` path segment
/// (literal or percent-encoded) is rejected rather than normalised away.
fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    if rest.contains(['?', '#', ';', '\\', '\0']) {
        return None;
    }
    if rest
        .split('/')
        .any(|seg| matches!(seg.to_ascii_lowercase().replace("%2e", ".").as_str(), "." | ".."))
    {
        return None;
    }
    let url = url::Url::parse(uri).ok()?;
    if url.scheme() != "file" || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    if !matches!(url.host_str(), None | Some("") | Some("localhost")) {
        return None;
    }
    let path = url.to_file_path().ok()?;
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return None;
    }
    Some(path)
}

fn is_strictly_within_workspace(candidate: &Path, workspace_canon: &Path) -> bool {
    candidate.starts_with(workspace_canon) && candidate != workspace_canon
}

fn resolve_jj_binary_for_workspace() -> PathBuf {
    if let Some(explicit) = std::env::var_os("BOSS_JJ_BIN").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(&explicit);
        return fs::canonicalize(&path).unwrap_or(path);
    }
    PathBuf::from("jj")
}

fn enumerate_tracked_workspace_paths(workspace_canon: &Path) -> anyhow::Result<Vec<String>> {
    let dot_jj = workspace_canon.join(".jj");
    if let Ok(meta) = fs::symlink_metadata(&dot_jj)
        && meta.file_type().is_symlink()
    {
        bail!(
            "kiro configuration integrity mismatch (scope=workspace): {} is a symlink",
            dot_jj.display()
        );
    }
    let dot_git = workspace_canon.join(".git");
    if let Ok(meta) = fs::symlink_metadata(&dot_git)
        && meta.file_type().is_symlink()
    {
        bail!(
            "kiro configuration integrity mismatch (scope=workspace): {} is a symlink",
            dot_git.display()
        );
    }

    let ws_str = workspace_canon.display().to_string();
    let mut cmd = if dot_jj.is_dir() {
        let mut c = Command::new(resolve_jj_binary_for_workspace());
        c.args([
            "--ignore-working-copy",
            "--no-pager",
            "--color=never",
            "-R",
            &ws_str,
            "file",
            "list",
            "-T",
            "path.display() ++ \"\\0\"",
        ]);
        c
    } else if dot_git.is_dir() || dot_git.is_file() {
        let mut c = Command::new("git");
        c.args(["-C", &ws_str, "ls-files", "-z"]);
        c
    } else {
        return Ok(Vec::new());
    };
    cmd.current_dir(workspace_canon).stdin(Stdio::null());

    let output = crate::bounded_command::run_bounded_as(
        &mut cmd,
        WORKSPACE_VCS_ENUM_TIMEOUT,
        "kiro workspace tracked-file check failed",
    )
    .with_context(|| {
        format!(
            "kiro configuration integrity mismatch: failed to enumerate tracked workspace files in {}",
            workspace_canon.display()
        )
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "kiro configuration integrity mismatch: failed to enumerate tracked workspace files in {} ({}): {}",
            workspace_canon.display(),
            output.status,
            stderr.trim()
        );
    }
    let stdout = std::str::from_utf8(&output.stdout).with_context(|| {
        format!(
            "kiro configuration integrity mismatch: non-UTF-8 tracked path in {}",
            workspace_canon.display()
        )
    })?;
    Ok(stdout
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect())
}

/// "Tracked" means present in the last jj snapshot (`jj file list
/// --ignore-working-copy`; the gate must not snapshot, which would mutate the
/// workspace) or in the git index (`git ls-files`, which includes staged-only
/// files). A worker-created `AGENTS.md` that Kiro loads before the next
/// snapshot is therefore rejected, fail-closed.
///
/// Derive the expected workspace-layer steering file paths from repo-tracked
/// `AGENTS.md` files (at root or nested directories) whose canonical target is
/// a regular file strictly inside `workspace_canon`.
///
/// Kiro 3.8.2 (`@kiro/agent` KAS 0.66.146) loads exact-case `AGENTS.md` from
/// the workspace root (`inclusion: "always"`) and nested workspace directories
/// (`inclusion: "fileMatch"`, outside `.kiro/steering/`) as `workspace`-layer
/// `steering` resources. Other repository files (such as `CLAUDE.md`) are not
/// loaded as steering by Kiro.
fn expected_workspace_steering_paths(workspace_canon: &Path) -> anyhow::Result<BTreeSet<PathBuf>> {
    let mut allowed = BTreeSet::new();
    for rel_str in enumerate_tracked_workspace_paths(workspace_canon)? {
        let rel = Path::new(&rel_str);
        if rel.is_absolute() {
            continue;
        }
        let mut components = rel.components();
        let Some(Component::Normal(first)) = components.next() else {
            continue;
        };
        if components.any(|c| !matches!(c, Component::Normal(_))) {
            continue;
        }
        if first
            .to_str()
            .is_some_and(|root| FORBIDDEN_REPO_STEERING_ROOTS.contains(&root))
        {
            continue;
        }
        if rel.file_name() != Some(OsStr::new(REPO_STEERING_FILENAME)) {
            continue;
        }
        let candidate = workspace_canon.join(rel);
        let Some(parent) = candidate.parent() else {
            continue;
        };
        let (Ok(parent_canon), Ok(target_canon)) = (fs::canonicalize(parent), fs::canonicalize(&candidate)) else {
            continue;
        };
        if !parent_canon.starts_with(workspace_canon) {
            continue;
        }
        if !target_canon.is_file() || !is_strictly_within_workspace(&target_canon, workspace_canon) {
            continue;
        }
        allowed.insert(parent_canon.join(REPO_STEERING_FILENAME));
    }
    Ok(allowed)
}

/// Verify Kiro's own `KIRO_DUMP_CONFIGURATION` snapshot for `session_id`.
/// Returns `Ok(false)` while Kiro has not yet written the session's snapshot.
pub fn verify_merged_configuration_dump(manifest: &KiroIntegrityManifest, session_id: &str) -> anyhow::Result<bool> {
    let session_dump_dir = manifest.dump_dir.join(session_id);
    if !session_dump_dir.is_dir() {
        return Ok(false);
    }
    let mut snapshots: Vec<PathBuf> = fs::read_dir(&session_dump_dir)?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
        .collect();
    snapshots.sort();
    let Some(latest) = snapshots.last() else {
        return Ok(false);
    };

    let raw = match fs::read_to_string(latest) {
        Ok(s) if !s.trim().is_empty() => s,
        _ => return Ok(false),
    };
    let doc: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(_) => return Ok(false),
    };

    let resolution = doc
        .get("resolution")
        .context("KIRO_DUMP_CONFIGURATION snapshot missing `resolution`")?;

    // Verify resources: steering, skill, agent, hook, mcp-server, workflow, and any future type.
    let resources = resolution
        .get("resources")
        .and_then(|v| v.as_array())
        .context("KIRO_DUMP_CONFIGURATION snapshot `resolution.resources` must be an array")?;

    let expected_agent_path = fs::canonicalize(
        manifest
            .kiro_home
            .join("agents")
            .join(format!("{AGENT_PROFILE_NAME}.json")),
    )?;
    let expected_rules_path = if manifest.rules_sha256.is_some() {
        Some(fs::canonicalize(&manifest.rules_file)?)
    } else {
        None
    };
    let workspace_canon =
        fs::canonicalize(&manifest.workspace_path).unwrap_or_else(|_| manifest.workspace_path.clone());
    let allowed_repo_steering = expected_workspace_steering_paths(&workspace_canon)?;

    let mut saw_driver_agent = false;

    for group in resources {
        let rtype = group.get("type").and_then(|v| v.as_str()).unwrap_or("<unknown>");
        let items = group
            .get("items")
            .and_then(|v| v.as_array())
            .context("KIRO_DUMP_CONFIGURATION resource group missing `items`")?;
        for item in items {
            let layer = item.get("layer").and_then(|v| v.as_str()).unwrap_or("<unknown>");
            let krn = item.get("krn").and_then(|v| v.as_str()).unwrap_or("<unknown>");
            if layer == "kiro-agent-defaults" {
                continue;
            }
            let uri = item
                .get("readFrom")
                .and_then(|r| r.get("uri"))
                .and_then(|u| u.as_str())
                .unwrap_or("");
            let raw_path = file_uri_to_path(uri);
            let resolved_target = raw_path.as_deref().and_then(|p| fs::canonicalize(p).ok());
            let entry_in_parent = raw_path.as_deref().and_then(|p| {
                let name = p.file_name()?;
                let parent_canon = fs::canonicalize(p.parent()?).ok()?;
                Some(parent_canon.join(name))
            });

            if rtype == "agent"
                && layer == "user-local"
                && resolved_target.as_deref() == Some(expected_agent_path.as_path())
            {
                let standing = item
                    .get("standing")
                    .and_then(|s| s.get("kind"))
                    .and_then(|k| k.as_str())
                    .unwrap_or("");
                if standing != "active" {
                    bail!(
                        "kiro configuration integrity mismatch in {}: driver agent profile {} has standing {:?} instead of \"active\"",
                        latest.display(),
                        expected_agent_path.display(),
                        standing
                    );
                }
                saw_driver_agent = true;
                continue;
            }

            if rtype == "steering"
                && layer == "user-local"
                && let Some(rules_canon) = &expected_rules_path
                && resolved_target.as_deref() == Some(rules_canon.as_path())
            {
                continue;
            }

            if rtype == "steering"
                && layer == "workspace"
                && raw_path.as_deref().and_then(Path::file_name) == Some(OsStr::new(REPO_STEERING_FILENAME))
                && let Some(entry_path) = &entry_in_parent
                && allowed_repo_steering.contains(entry_path)
                && let Some(target_path) = &resolved_target
                && target_path.is_file()
                && is_strictly_within_workspace(target_path, &workspace_canon)
            {
                // A present `value.uri` must be a string equal to `readFrom.uri`
                // (matches the Python verifier); any other type is rejected.
                let value_uri_ok = item
                    .get("value")
                    .and_then(|v| v.get("uri"))
                    .is_none_or(|u| u.as_str() == Some(uri));
                if value_uri_ok {
                    continue;
                }
            }

            bail!(
                "kiro configuration integrity mismatch in {}: unexpected {rtype} resource {krn:?} from layer {layer:?} (uri={uri:?}); workspace steering is admitted only for AGENTS.md files tracked in the last jj snapshot (or git index), so a newly created or renamed AGENTS.md must be snapshotted/committed first",
                latest.display()
            );
        }
    }

    if !saw_driver_agent {
        bail!(
            "kiro configuration integrity mismatch in {}: driver agent profile {} missing from merged configuration report",
            latest.display(),
            expected_agent_path.display()
        );
    }

    // Verify settings contributions against the measured layer/key allow-list.
    let settings = resolution
        .get("settings")
        .and_then(|v| v.as_array())
        .context("KIRO_DUMP_CONFIGURATION snapshot `resolution.settings` must be an array")?;
    for setting in settings {
        let krn = setting.get("krn").and_then(|v| v.as_str()).unwrap_or("<unknown>");
        let Some(contributions) = setting.get("contributions").and_then(|v| v.as_array()) else {
            continue;
        };
        for contrib in contributions {
            let layer = contrib.get("layer").and_then(|v| v.as_str()).unwrap_or("<unknown>");
            let allowed = match layer {
                "kiro-agent-defaults" | "client-defaults" | "session" => true,
                "kiro-service" => ALLOWED_SERVICE_SETTING_PREFIXES
                    .iter()
                    .any(|prefix| krn.starts_with(prefix)),
                "user-synced" => krn == "krn:::setting/cloudMemory",
                "kiro-agent" => krn == "krn:::setting/knowledge",
                "client-connection" => krn == "krn:::setting/codeReview",
                // Refuse organization, machine, user-local, workspace, agent, or unknown layers.
                _ => false,
            };
            if !allowed {
                bail!(
                    "kiro configuration integrity mismatch in {}: disallowed setting contribution {krn:?} from layer {layer:?}",
                    latest.display()
                );
            }
        }
    }

    Ok(true)
}

// ---------------------------------------------------------------------------
// 4. Composite pre-handshake, post-handshake & turn-boundary gates
// ---------------------------------------------------------------------------

pub fn verify_pre_handshake(manifest: &KiroIntegrityManifest) -> anyhow::Result<SettingsLogCheck> {
    verify_digests_and_profile(manifest)?;
    verify_on_disk_scopes(manifest)?;

    let Some(bound) = verify_session_json(manifest)? else {
        return Ok(SettingsLogCheck::NotYetInitialized);
    };
    if !verify_kas_and_launcher_logs(manifest)? {
        return Ok(SettingsLogCheck::NotYetInitialized);
    }
    if !verify_merged_configuration_dump(manifest, &bound.session_id)? {
        return Ok(SettingsLogCheck::NotYetInitialized);
    }

    let bound_path = manifest.control_dir.join(BOUND_SESSION_FILENAME);
    check_private_entry(&bound_path)?;
    crate::initial_prompt::write_private(&bound_path, &serde_json::to_vec_pretty(&bound)?)?;
    Ok(SettingsLogCheck::ConsistentSoFar)
}

pub fn verify_post_handshake(manifest: &KiroIntegrityManifest) -> anyhow::Result<SettingsLogCheck> {
    if verify_pre_handshake(manifest)? == SettingsLogCheck::NotYetInitialized {
        return Ok(SettingsLogCheck::NotYetInitialized);
    }
    let bound_raw = fs::read_to_string(manifest.control_dir.join(BOUND_SESSION_FILENAME))
        .context("reading bound Kiro session record")?;
    let bound: BoundSessionRecord = serde_json::from_str(&bound_raw)?;

    let messages_path = manifest
        .kiro_home
        .join("sessions")
        .join(&bound.workspace_key)
        .join(&bound.session_id)
        .join("messages.jsonl");

    let mut turn_starts = 0usize;
    let mut hook_blocked_recorded = false;
    if messages_path.is_file() {
        let content = fs::read_to_string(&messages_path)?;
        for line in content.lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(payload) = row.get("payload") else {
                continue;
            };
            let kind = payload.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if kind == "turn_start" {
                turn_starts += 1;
            }
            if kind == "ContextualHookInvoked"
                && payload.get("name").and_then(|v| v.as_str()) == Some("boss-UserPromptSubmit")
                && payload.get("exitCode").and_then(|v| v.as_i64()) == Some(2)
            {
                hook_blocked_recorded = true;
            }
        }
    }

    if turn_starts > manifest.baseline_turn_starts {
        bail!(
            "kiro configuration integrity mismatch: check line started a model turn (turn_starts={turn_starts}, baseline={}) without being blocked by Boss's UserPromptSubmit hook",
            manifest.baseline_turn_starts
        );
    }

    let attestation_path = manifest.control_dir.join(HANDSHAKE_ATTESTATION_FILENAME);
    if !attestation_path.is_file() {
        return Ok(SettingsLogCheck::NotYetInitialized);
    }
    check_private_entry(&attestation_path)?;
    let att_raw = fs::read_to_string(&attestation_path)?;
    let att: HandshakeAttestation = match serde_json::from_str(&att_raw) {
        Ok(v) => v,
        Err(_) => return Ok(SettingsLogCheck::NotYetInitialized),
    };
    if !att.blocked || att.hook_event_name != "UserPromptSubmit" {
        bail!("kiro configuration integrity mismatch: invalid handshake attestation record");
    }
    if att.session_id != bound.session_id {
        bail!(
            "kiro configuration integrity mismatch: UserPromptSubmit hook fired for session {:?}, expected bound session {:?}",
            att.session_id,
            bound.session_id
        );
    }
    let att_cwd = fs::canonicalize(&att.cwd).unwrap_or_else(|_| PathBuf::from(&att.cwd));
    let ws_canon = fs::canonicalize(&manifest.workspace_path).unwrap_or_else(|_| manifest.workspace_path.clone());
    if att_cwd != ws_canon {
        bail!(
            "kiro configuration integrity mismatch: UserPromptSubmit hook cwd {} differs from workspace {}",
            att_cwd.display(),
            ws_canon.display()
        );
    }

    if !hook_blocked_recorded {
        return Ok(SettingsLogCheck::NotYetInitialized);
    }

    Ok(SettingsLogCheck::ConsistentSoFar)
}

/// Verify configuration integrity at a turn boundary or during runtime supervision:
/// rechecks rendered digests and scopes, confirms the pre-brief handshake held, and
/// once a real turn has progressed past `turn_start` (`assistant`, `tool_call`, or
/// `turn_end`), requires the `SessionStart` attestation for the bound `session_id`.
pub fn verify_turn_boundary(manifest: &KiroIntegrityManifest) -> anyhow::Result<SettingsLogCheck> {
    verify_digests_and_profile(manifest)?;
    verify_on_disk_scopes(manifest)?;

    let bound_path = manifest.control_dir.join(BOUND_SESSION_FILENAME);
    if !bound_path.is_file() {
        return verify_pre_handshake(manifest);
    }
    let bound: BoundSessionRecord = serde_json::from_str(&fs::read_to_string(&bound_path)?)?;
    let attestation_path = manifest.control_dir.join(HANDSHAKE_ATTESTATION_FILENAME);
    if !attestation_path.is_file() {
        return Ok(SettingsLogCheck::NotYetInitialized);
    }
    let att: HandshakeAttestation = serde_json::from_str(&fs::read_to_string(&attestation_path)?)?;
    if !att.blocked || att.session_id != bound.session_id {
        bail!(
            "kiro configuration integrity mismatch: handshake attestation does not match bound session {}",
            bound.session_id
        );
    }

    let messages_path = manifest
        .kiro_home
        .join("sessions")
        .join(&bound.workspace_key)
        .join(&bound.session_id)
        .join("messages.jsonl");
    if messages_path.is_file() {
        let content = fs::read_to_string(&messages_path)?;
        let mut turn_starts = 0usize;
        let mut past_turn_start = false;
        for line in content.lines() {
            let Ok(row) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let kind = row
                .get("payload")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("");
            if kind == "turn_start" {
                turn_starts += 1;
            } else if turn_starts > manifest.baseline_turn_starts
                && matches!(kind, "assistant" | "tool_call" | "usage_summary" | "turn_end")
            {
                past_turn_start = true;
            }
        }
        // On a fresh session (`resume_session_id.is_none()`), `SessionStart` fires 20ms after the
        // first `turn_start`, before any assistant output or `turn_end`. If the first turn has
        // reached assistant output or ended without `SessionStart`, fail the run.
        if manifest.resume_session_id.is_none() && past_turn_start {
            verify_first_turn_session_start(manifest, &bound.session_id)?;
        }
    }

    Ok(SettingsLogCheck::ConsistentSoFar)
}

pub fn verify_first_turn_session_start(
    manifest: &KiroIntegrityManifest,
    expected_session_id: &str,
) -> anyhow::Result<()> {
    let path = manifest.control_dir.join(SESSION_START_ATTESTATION_FILENAME);
    if !path.is_file() {
        bail!(
            "kiro configuration integrity mismatch: SessionStart hook did not fire during the first turn for session {expected_session_id}"
        );
    }
    check_private_entry(&path)?;
    let att: SessionStartAttestation =
        serde_json::from_str(&fs::read_to_string(&path)?).context("parsing Kiro SessionStart attestation")?;
    if att.hook_event_name != "SessionStart" || att.session_id != expected_session_id {
        bail!(
            "kiro configuration integrity mismatch: SessionStart hook recorded session {:?}, expected {:?}",
            att.session_id,
            expected_session_id
        );
    }
    Ok(())
}

/// [`crate::SettingsLogCheckSpec::verify`] entry point for `KiroDriver`.
pub fn verify_runtime_state(state: &crate::DriverRuntimeState) -> anyhow::Result<SettingsLogCheck> {
    let runtime = KiroRuntimeState::from_driver_runtime_state(state)?;
    let manifest = read_manifest(&runtime.control_dir.join(INTEGRITY_MANIFEST_FILENAME))?;
    verify_turn_boundary(&manifest)
}

/// Standalone Python verifier written to `<control_dir>/kiro-integrity-check.py`
/// and invoked by `initial_prompt.py` for `--phase pre-handshake` and `--phase post-handshake`.
/// Exit 0 = verified; exit 75 (`EX_TEMPFAIL`) = still initializing; exit 1 = fatal mismatch.
pub const KIRO_INTEGRITY_CHECK_PY_TEMPLATE: &str = r#"#!/usr/bin/env python3
"""Standalone pre-brief configuration-integrity verifier for same-major Kiro/KAS versions at or above the qualified floors."""

from __future__ import annotations

import argparse
import fcntl
import time
import hashlib
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import urllib.parse

EX_TEMPFAIL = 75


def compatible_version(observed, floor):
    def triplet(value):
        if not isinstance(value, str) or re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", value) is None:
            return None
        parts = tuple(int(part) for part in value.split("."))
        return parts if all(part <= 18446744073709551615 for part in parts) else None

    version, minimum = triplet(observed), triplet(floor)
    return version is not None and minimum is not None and version[0] == minimum[0] and version >= minimum

ALL_CAPABILITIES = (
    "all", "builtin", "filesystem", "fs_read", "fs_write", "shell",
    "web_fetch", "web_search", "mcp", "subagent", "skill", "power",
    "context", "diagnostics", "workflow", "sessions", "code_review", "sandbox_network",
)
QUALIFIED_CAPABILITIES = ("fs_read", "fs_write", "shell")
DENIED_LEAF_CAPABILITIES = (
    "web_fetch", "web_search", "mcp", "subagent", "skill", "power",
    "context", "diagnostics", "workflow", "sessions", "code_review", "sandbox_network",
)
QUALIFIED_TOOLS = [
    "read_file", "list_directory", "file_search", "grep_search",
    "fs_write", "str_replace", "fs_append", "delete_file", "execute_bash",
]
EXCLUDED_TOOLS = [
    "disclose_context", "job_list", "job_cancel",
    "control_bash_process", "control_pwsh_process", "control_process",
    "list_processes", "get_process_output",
]
LIFECYCLE_EVENTS = ("SessionStart", "UserPromptSubmit", "Stop", "SessionEnd")
MEDIATED_HOOK_EVENTS = ("SessionStart", "UserPromptSubmit", "Stop", "SessionEnd", "PostToolUse")
PERMISSION_HOOK_TIMEOUT_SECS = 30
# KIRO_SHELL_GUARD_CONSTANTS_FRAGMENT
ALLOWED_SERVICE_PREFIXES = (
    "krn:::setting/validation",
    "krn:::setting/cloudMemory",
    "krn:::setting/modelFallback/",
)


class PendingError(Exception):
    pass


class IntegrityError(Exception):
    pass


def is_kiro_home_sessions_link(path: Path) -> bool:
    return path.name == "sessions" and path.parent.name == "kiro-home" and os.path.islink(path)


def check_private_entry(path: Path) -> None:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return
    if os.path.islink(path):
        raise IntegrityError(f"private path {path} is a symlink or shared hard link")
    if os.path.isfile(path) and st.st_nlink != 1:
        raise IntegrityError(f"private path {path} is a symlink or shared hard link")


def check_private_tree(path: Path, durable_sessions: Path) -> None:
    if is_kiro_home_sessions_link(path):
        expected = Path(os.path.realpath(durable_sessions))
        actual = Path(os.path.realpath(path))
        if actual != expected:
            raise IntegrityError(f"sessions link {path} targets {actual}; expected {expected}")
        check_private_tree(actual, durable_sessions)
        return
    check_private_entry(path)
    if path.is_dir() and not path.is_symlink():
        for child in path.iterdir():
            check_private_tree(child, durable_sessions)


def sha256_prefixed(path: Path) -> str:
    check_private_entry(path)
    try:
        data = path.read_bytes()
    except OSError as exc:
        raise IntegrityError(f"cannot read rendered file {path}: {exc}") from exc
    return "sha256:" + hashlib.sha256(data).hexdigest()


def verify_digests_and_profile(manifest: dict) -> None:
    for name, entry in manifest["digests"].items():
        p = Path(entry["path"])
        observed = sha256_prefixed(p)
        if observed != entry["sha256"]:
            raise IntegrityError(
                f"digest drift in rendered artifact `{name}` ({p}): expected {entry['sha256']}, observed {observed}"
            )

    rules_file = Path(manifest["rules_file"])
    rules_sha = manifest.get("rules_sha256")
    if rules_sha is not None:
        if not rules_file.exists():
            raise IntegrityError(f"Boss worker rules file {rules_file} disappeared")
        observed = sha256_prefixed(rules_file)
        if observed != rules_sha:
            raise IntegrityError(f"digest drift in Boss worker rules ({rules_file})")
    elif rules_file.exists():
        raise IntegrityError(f"unattested steering file {rules_file} appeared in KIRO_HOME")

    profile_path = Path(manifest["digests"]["agent_profile"]["path"])
    profile = json.loads(profile_path.read_text())
    if profile.get("name") != "boss-worker":
        raise IntegrityError(f"unexpected agent profile name {profile.get('name')!r}")
    if profile.get("includeMcpJson") is not False or profile.get("includePowers") is not False:
        raise IntegrityError("agent profile must keep includeMcpJson=false and includePowers=false")
    if profile.get("resources") != []:
        raise IntegrityError("agent profile must keep resources=[]")

    has_auth_policy = "auth_policy" in manifest["digests"]
    expected_deny_only_cmd = None
    if has_auth_policy:
        auth_policy = json.loads(Path(manifest["digests"]["auth_policy"]["path"]).read_text())
        expected_perm_cmd = auth_policy.get("permission_command")
        if isinstance(expected_perm_cmd, str) and expected_perm_cmd:
            expected_deny_only_cmd = f"{expected_perm_cmd}{SHELL_PRE_TOOL_USE_COMMAND_SUFFIX}"
    rules = profile.get("permissions", {}).get("rules", [])
    hooks = profile.get("hooks", [])
    for hook in hooks:
        if "timeout" in hook.get("action", {}):
            raise IntegrityError(f"hook {hook.get('name')!r} places timeout inside action")
        if not isinstance(hook.get("timeout"), int) or hook["timeout"] < 0 or (hook["timeout"] == 0 and hook.get("trigger") != "PreToolUse"):
            raise IntegrityError(f"hook {hook.get('name')!r} invalid top-level timeout")
        if hook.get("trigger") == "PreToolUse":
            cmd = hook.get("action", {}).get("command", "")
            if expected_deny_only_cmd is None or cmd != expected_deny_only_cmd:
                raise IntegrityError(f"hook {hook.get('name')!r} uses PreToolUse and could allow early")

    if not has_auth_policy:
        if profile.get("tools") != [] or profile.get("excludedTools", []) != []:
            raise IntegrityError("unconfigured agent profile must keep tools=[] and excludedTools=[]")
        seen = set()
        for rule in rules:
            cap = rule.get("capability")
            if rule.get("effect") != "deny" or "match" in rule or "exclude" in rule:
                raise IntegrityError(f"capability {cap!r} is not an unconditional deny")
            seen.add(cap)
        missing = [c for c in ALL_CAPABILITIES if c not in seen]
        if missing or len(seen) != len(ALL_CAPABILITIES):
            raise IntegrityError(f"agent profile capability set mismatch; missing={missing}")
        if len(hooks) != len(LIFECYCLE_EVENTS):
            raise IntegrityError(f"agent profile hook count mismatch ({len(hooks)})")
        for hook, event in zip(hooks, LIFECYCLE_EVENTS):
            if hook.get("trigger") != event:
                raise IntegrityError(f"hook {hook.get('name')!r} invalid trigger")
    else:
        for exec_key in ("permission_adapter", "forwarder"):
            if exec_key not in manifest["digests"]:
                raise IntegrityError(f"manifest missing {exec_key}")
            ep = Path(manifest["digests"][exec_key]["path"])
            if not os.access(ep, os.X_OK):
                raise IntegrityError(f"{exec_key} ({ep}) is not executable")
        auth_policy = json.loads(Path(manifest["digests"]["auth_policy"]["path"]).read_text())
        expected_perm_cmd = auth_policy.get("permission_command")
        if profile.get("tools") != QUALIFIED_TOOLS:
            raise IntegrityError(f"mediated agent profile tools mismatch: {profile.get('tools')!r}")
        if profile.get("excludedTools") != EXCLUDED_TOOLS:
            raise IntegrityError(f"mediated agent profile excludedTools mismatch: {profile.get('excludedTools')!r}")
        seen = {}
        for rule in rules:
            cap = rule.get("capability")
            eff = rule.get("effect")
            if "match" in rule or "exclude" in rule or cap in seen:
                raise IntegrityError(f"invalid or duplicate capability rule {cap!r}")
            if eff == "allow" and cap != "shell":
                raise IntegrityError(f"capability {cap!r} uses forbidden allow effect")
            seen[cap] = eff
        expected_map = {c: "ask" for c in QUALIFIED_CAPABILITIES}
        expected_map["shell"] = "allow"
        expected_map.update({c: "deny" for c in DENIED_LEAF_CAPABILITIES})
        if seen != expected_map:
            raise IntegrityError(f"mediated capability rules mismatch: {seen!r}")
        if len(hooks) != 7:
            raise IntegrityError(f"mediated agent profile hook count mismatch ({len(hooks)})")
        for hook, event in zip(hooks[:5], MEDIATED_HOOK_EVENTS):
            if hook.get("trigger") != event:
                raise IntegrityError(f"hook {hook.get('name')!r} invalid trigger {hook.get('trigger')!r}")
        perm_hooks = [h for h in hooks[5:] if h.get("trigger") == "PermissionRequest"]
        if len(perm_hooks) != 1:
            raise IntegrityError("mediated agent profile must define exactly one PermissionRequest hook")
        ph = perm_hooks[0]
        if (
            ph.get("name") != "boss-PermissionRequest"
            or ph.get("timeout") != PERMISSION_HOOK_TIMEOUT_SECS
            or ph.get("matcher") is not None
            or ph.get("action", {}).get("command") != expected_perm_cmd
        ):
            raise IntegrityError("boss-PermissionRequest hook mismatch against auth_policy")
        shell_hooks = [h for h in hooks[5:] if h.get("trigger") == "PreToolUse"]
        if len(shell_hooks) != 1:
            raise IntegrityError("shell allow requires exactly one Boss PreToolUse guard")
        sh = shell_hooks[0]
        if (
            sh.get("name") != SHELL_PRE_TOOL_USE_HOOK_NAME
            or sh.get("matcher") != SHELL_PRE_TOOL_USE_MATCHER
            or sh.get("timeout") != 0
            or sh.get("action", {}).get("type") != "command"
            or sh.get("action", {}).get("command") != expected_deny_only_cmd
        ):
            raise IntegrityError("boss-PreToolUse-shell mismatch against auth_policy")

    cli_settings = json.loads(Path(manifest["digests"]["cli_settings"]["path"]).read_text())
    if cli_settings not in KIRO_CLI_SETTINGS:
        raise IntegrityError("settings/cli.json must match the rendered compaction policy")


def refuse_any_in(directory: Path, scope: str) -> None:
    if directory.is_symlink() or directory.is_file():
        raise IntegrityError(f"(scope={scope}): foreign entry {directory}")
    if directory.is_dir():
        for child in directory.rglob("*"):
            if child.is_file() or child.is_symlink():
                raise IntegrityError(f"(scope={scope}): foreign file {child}")


def verify_on_disk_scopes(manifest: dict) -> None:
    kiro_home = Path(manifest["kiro_home"])
    process_home = Path(manifest["process_home"])
    workspace = Path(manifest["workspace_path"])
    control_dir = Path(manifest["control_dir"])

    durable = manifest.get("durable_sessions_dir")
    if not durable:
        raise IntegrityError("integrity manifest is missing durable_sessions_dir")
    durable_sessions = Path(durable)
    check_private_tree(kiro_home, durable_sessions)
    check_private_tree(control_dir, durable_sessions)

    dot_kiro = workspace / ".kiro"
    if dot_kiro.is_symlink() or dot_kiro.is_file():
        raise IntegrityError(f"(scope=workspace): unexpected {dot_kiro}")
    if dot_kiro.is_dir():
        for child in dot_kiro.iterdir():
            if child.name == ".gitignore" and child.is_file() and not child.is_symlink():
                if child.read_text(errors="replace") == "*\n":
                    continue
            owned = manifest.get("workspace_agents_identity")
            if owned and child.name == "agents" and child.is_dir() and not child.is_symlink():
                observed = child.stat()
                root_stat = dot_kiro.stat()
                same_root = (root_stat.st_dev, root_stat.st_ino) == (owned["root"]["dev"], owned["root"]["ino"])
                same_agents = (observed.st_dev, observed.st_ino) == (owned["agents"]["dev"], owned["agents"]["ino"])
                if same_root and same_agents and not any(child.iterdir()):
                    continue
            raise IntegrityError(f"(scope=workspace): foreign workspace Kiro configuration {child}")

    for ws_rel, label in ((".agents/skills", "workspace (.agents/skills)"), (".amazonq", "workspace (.amazonq)")):
        cand = workspace / ws_rel
        if cand.exists() or cand.is_symlink():
            refuse_any_in(cand, label)

    for ph_rel, label in ((".kiro", "process-home (~/.kiro)"), (".agents/skills", "process-home (~/.agents/skills)")):
        cand = process_home / ph_rel
        if cand.exists() or cand.is_symlink():
            refuse_any_in(cand, label)

    managed = Path(manifest["managed_settings_path"])
    if managed.exists() or managed.is_symlink():
        raise IntegrityError(f"(scope=machine): administration-managed settings file {managed} is present")
    prefs_dir = Path(manifest["managed_prefs_dir"])
    for domain in ("dev.kiro.cli.plist", "dev.kiro.desktop.plist"):
        plist = prefs_dir / domain
        if plist.exists() or plist.is_symlink():
            raise IntegrityError(f"(scope=machine): macOS managed preference {plist} is present")

    # Secret store check inside KIRO_HOME
    for child in kiro_home.rglob("*"):
        rel_parts = child.relative_to(kiro_home).parts
        if rel_parts and rel_parts[0] in ("sessions", "logs", "session-index", "session-relationships", "session-leases"):
            continue
        low = child.name.lower()
        if low == "data.sqlite3" or low.endswith(".sqlite3") or "secret" in low or low in ("credentials.json", "auth.json"):
            raise IntegrityError(f"(scope=user-local): unexpected credential/secret store {child} inside private KIRO_HOME")

    for subdir, scope in (
        ("hooks", "user-local hooks"),
        ("workspace-roots", "user-local per-workspace permissions"),
        ("skills", "user-local skills"),
        ("powers", "user-local powers"),
        ("enterprise-management", "organization enterprise-management"),
        ("cloud-cache", "cloud configuration cache"),
    ):
        cand = kiro_home / subdir
        if cand.exists() or cand.is_symlink():
            refuse_any_in(cand, scope)

    agents_dir = kiro_home / "agents"
    if agents_dir.is_dir():
        for child in agents_dir.iterdir():
            if child.name != "boss-worker.json":
                raise IntegrityError(f"(scope=user-local agents): foreign agent profile {child}")

    steering_dir = kiro_home / "steering"
    if steering_dir.is_dir():
        allow_rules = manifest.get("rules_sha256") is not None
        for child in steering_dir.iterdir():
            if not (allow_rules and child.name == "boss-worker-rules.md"):
                raise IntegrityError(f"(scope=user-local steering): foreign steering file {child}")

    settings_dir = kiro_home / "settings"
    if settings_dir.is_dir():
        for child in settings_dir.iterdir():
            if child.name not in ("cli.json", "survey_state.json", "feed_state.json"):
                raise IntegrityError(f"(scope=user-local settings): foreign settings file {child}")

    identities_dir = kiro_home / "identities"
    if identities_dir.is_dir():
        for child in identities_dir.glob("*/settings/kiro-agent.json"):
            obj = json.loads(child.read_text())
            if not isinstance(obj, dict) or set(obj.keys()) - {"migrations"}:
                raise IntegrityError(f"(scope=kiro-agent): unexpected keys in {child}")


def verify_session_and_logs(manifest: dict) -> tuple[str, str]:
    kiro_home = Path(manifest["kiro_home"])
    durable = manifest.get("durable_sessions_dir")
    if not durable:
        raise IntegrityError("integrity manifest is missing durable_sessions_dir")
    sessions_link = kiro_home / "sessions"
    if not sessions_link.exists() and not os.path.islink(sessions_link):
        raise PendingError("waiting for session.json under KIRO_HOME/sessions")
    expected = Path(os.path.realpath(durable))
    actual = Path(os.path.realpath(sessions_link))
    if actual != expected:
        raise IntegrityError(f"sessions link {sessions_link} targets {actual}; expected {expected}")
    sessions_root = expected
    if not sessions_root.is_dir():
        raise PendingError("waiting for session.json under KIRO_HOME/sessions")

    found = []
    for ws_dir in sessions_root.iterdir():
        if ws_dir.name == "cli" or not ws_dir.is_dir():
            continue
        for sess_dir in ws_dir.iterdir():
            if sess_dir.name.startswith("."):
                continue
            sj = sess_dir / "session.json"
            if os.path.lexists(sj):
                check_private_entry(sj)
                found.append((ws_dir.name, sess_dir.name, sj))
    if not found:
        raise PendingError("waiting for session.json creation")

    resume_id = manifest.get("resume_session_id")
    if resume_id:
        matches = [item for item in found if item[1] == resume_id]
        if not matches:
            raise IntegrityError(f"expected resumed session {resume_id}, found {[x[1] for x in found]}")
        ws_key, session_id, sj_path = matches[0]
    else:
        if len(found) > 1:
            raise IntegrityError(f"expected single session in fresh KIRO_HOME, found {[x[1] for x in found]}")
        ws_key, session_id, sj_path = found[0]

    try:
        sdata = json.loads(sj_path.read_text())
    except ValueError as exc:
        raise PendingError("session.json write in progress") from exc

    mode_id = sdata.get("_meta", {}).get("kiro", {}).get("modeId")
    if mode_id != "boss-worker":
        raise IntegrityError(f"session.json modeId={mode_id!r}, expected 'boss-worker'")
    if sdata.get("modelId") != manifest["expected_model"]:
        raise IntegrityError(f"session.json modelId={sdata.get('modelId')!r}, expected {manifest['expected_model']!r}")
    expected_effort = manifest.get("expected_effort")
    if expected_effort and sdata.get("effortLevel") != expected_effort:
        raise PendingError(f"waiting for effortLevel={expected_effort!r} in session.json (observed {sdata.get('effortLevel')!r})")
    if not expected_effort and sdata.get("modelId") == "amazon-ergo" and sdata.get("effortLevel") not in (None,):
        raise IntegrityError(
            f"amazon-ergo session.json effortLevel={sdata.get('effortLevel')!r}; this model offers no effort levels"
        )

    ws_real = str(Path(manifest["workspace_path"]).resolve())
    roots = [str(Path(p).resolve()) for p in sdata.get("rootPaths", [])]
    if roots != [ws_real]:
        raise IntegrityError(f"session.json rootPaths={roots!r} differs from workspace {[ws_real]!r}")

    logs_root = kiro_home / "logs"
    kiro_logs = sorted(logs_root.glob("*/kiro.log")) if logs_root.is_dir() else []
    if not kiro_logs:
        raise PendingError("waiting for kiro.log")
    log_text = kiro_logs[-1].read_text(errors="replace")
    if "agent.userConfigDir.ignored" in log_text:
        raise IntegrityError("KAS ignored KIRO_HOME (agent.userConfigDir.ignored)")
    # CLI 3.8.1 / KAS 0.66.145 does not emit agent.userConfigDir.resolved at debug or trace.
    # Positive KIRO_HOME binding is verified fail-closed via `Initializing persistence at
    # <KIRO_HOME>/sessions` below plus the active `user-local` agent `readFrom.uri` in verify_dump.
    saw_ua = False
    for line in log_text.splitlines():
        if "userAgent.gate.decided" in line:
            message = json.loads(line).get("message", "")
            record = json.loads(message.split("userAgent.gate.decided ", 1)[1])
            tokens = record.get("customUserAgent", "").split()
            cli_tokens = [token for token in tokens if token.startswith("KiroCLI/")]
            kas_tokens = [token for token in tokens if token.startswith("KAS/")]
            if (len(cli_tokens) != 1 or len(kas_tokens) != 1
                    or not compatible_version(cli_tokens[0][len("KiroCLI/"):], manifest.get("cli_version_floor"))
                    or not compatible_version(kas_tokens[0][len("KAS/"):], manifest.get("kas_version_floor"))):
                detail = f"unsupported Kiro/KAS version in kiro.log: {line.strip()}"
                if (len(kas_tokens) != 1
                        or not compatible_version(kas_tokens[0][len("KAS/"):], manifest.get("kas_version_floor"))):
                    detail += "\nBOSS_KIRO_LAUNCH_REFUSAL=" + json.dumps({
                        "kind": "unsupported_agent_server_version",
                        "observed": record.get("customUserAgent", ""),
                    })
                raise IntegrityError(detail)
            saw_ua = True
    if not saw_ua:
        raise PendingError("waiting for userAgent.gate.decided in kiro.log")

    sessions_real = (kiro_home / "sessions").resolve()
    persistence_ok = False
    for line in log_text.splitlines():
        try:
            message = json.loads(line).get("message", "")
        except ValueError:
            continue
        prefix = "Initializing persistence at "
        if message.startswith(prefix) and Path(message[len(prefix):]).resolve() == sessions_real:
            persistence_ok = True
    if not persistence_ok:
        raise IntegrityError("kiro.log did not initialize session persistence under private KIRO_HOME")

    chat_log = Path(manifest["tmp_dir"]) / "kiro-log" / "kiro-chat.log"
    if not chat_log.is_file():
        raise PendingError("waiting for kiro-chat.log auto-update suppression confirmation")
    if chat_log.is_file():
        chat_text = chat_log.read_text(errors="replace")
        if "Installing update" in chat_text or "Downloading update" in chat_text:
            raise IntegrityError("kiro-chat.log attempted an automatic update")
        if "Auto-install disabled; skipping background update check" not in chat_text:
            raise PendingError("waiting for auto-update suppression confirmation in kiro-chat.log")

    return ws_key, session_id


REPO_STEERING_FILENAME = "AGENTS.md"
FORBIDDEN_REPO_STEERING_ROOTS = frozenset({".kiro", ".agents", ".amazonq", ".git", ".jj"})


def file_uri_to_path(uri: str):
    # Must stay in lockstep with the Rust `file_uri_to_path`: reject query,
    # fragment, `;`, backslash, NUL and `.`/`..` segments (even percent-encoded).
    if not isinstance(uri, str) or not uri.startswith("file://"):
        return None
    rest = uri[len("file://"):]
    if any(ch in rest for ch in "?#;\\\x00"):
        return None
    if any(seg.lower().replace("%2e", ".") in (".", "..") for seg in rest.split("/")):
        return None
    parsed = urllib.parse.urlparse(uri)
    if parsed.scheme != "file" or parsed.netloc.lower() not in ("", "localhost"):
        return None
    raw_path = urllib.parse.unquote(parsed.path)
    if not raw_path.startswith("/") or "\x00" in raw_path:
        return None
    return Path(raw_path)


def is_strictly_within_workspace(candidate: Path, ws_real: Path) -> bool:
    try:
        rel = candidate.relative_to(ws_real)
    except ValueError:
        return False
    return bool(rel.parts)


def resolve_jj_binary() -> str:
    override = os.environ.get("BOSS_JJ_BIN", "").strip()
    if override:
        return os.path.realpath(override) if os.path.exists(override) else override
    return "jj"


def enumerate_tracked_workspace_paths(ws_real: Path) -> list[str]:
    dot_jj = ws_real / ".jj"
    dot_git = ws_real / ".git"
    if dot_jj.is_symlink():
        raise IntegrityError(f"(scope=workspace): unexpected {dot_jj}")
    if dot_git.is_symlink():
        raise IntegrityError(f"(scope=workspace): unexpected {dot_git}")

    if dot_jj.is_dir():
        argv = [
            resolve_jj_binary(),
            "--ignore-working-copy",
            "--no-pager",
            "--color=never",
            "-R",
            str(ws_real),
            "file",
            "list",
            "-T",
            'path.display() ++ "\\0"',
        ]
    elif dot_git.is_dir() or dot_git.is_file():
        argv = ["git", "-C", str(ws_real), "ls-files", "-z"]
    else:
        return []

    try:
        proc = subprocess.run(
            argv,
            cwd=str(ws_real),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=15,
            check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise IntegrityError(f"failed to enumerate tracked workspace files in {ws_real}: {exc}") from exc
    if proc.returncode != 0:
        detail = proc.stderr.decode("utf-8", "replace").strip()
        raise IntegrityError(
            f"failed to enumerate tracked workspace files in {ws_real} (exit {proc.returncode}): {detail}"
        )
    try:
        decoded = proc.stdout.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise IntegrityError(f"non-UTF-8 tracked path in {ws_real}: {exc}") from exc
    return [entry for entry in decoded.split("\x00") if entry]


def expected_workspace_steering_paths(ws_real: Path) -> set[Path]:
    allowed: set[Path] = set()
    for rel_str in enumerate_tracked_workspace_paths(ws_real):
        rel = Path(rel_str)
        if rel.is_absolute() or not rel.parts:
            continue
        if any(part in ("", ".", "..") for part in rel.parts):
            continue
        if rel.parts[0] in FORBIDDEN_REPO_STEERING_ROOTS:
            continue
        if rel.name != REPO_STEERING_FILENAME:
            continue
        candidate = ws_real / rel
        try:
            parent_real = candidate.parent.resolve(strict=True)
            target_real = candidate.resolve(strict=True)
        except OSError:
            continue
        if parent_real != ws_real and not is_strictly_within_workspace(parent_real, ws_real):
            continue
        if not target_real.is_file() or not is_strictly_within_workspace(target_real, ws_real):
            continue
        allowed.add(parent_real / REPO_STEERING_FILENAME)
    return allowed


def verify_dump(manifest: dict, session_id: str) -> None:
    dump_dir = Path(manifest["dump_dir"]) / session_id
    snapshots = sorted(dump_dir.glob("*.json")) if dump_dir.is_dir() else []
    if not snapshots:
        raise PendingError(f"waiting for KIRO_DUMP_CONFIGURATION snapshot under {dump_dir}")
    try:
        doc = json.loads(snapshots[-1].read_text())
    except (OSError, ValueError) as exc:
        raise PendingError("configuration dump snapshot write in progress") from exc

    res = doc.get("resolution", {})
    expected_agent = (Path(manifest["kiro_home"]) / "agents" / "boss-worker.json").resolve()
    expected_rules = Path(manifest["rules_file"]).resolve() if manifest.get("rules_sha256") else None
    ws_real = Path(manifest["workspace_path"]).resolve()
    allowed_repo_docs = expected_workspace_steering_paths(ws_real)

    saw_agent = False
    for group in res.get("resources", []):
        rtype = group.get("type", "<unknown>")
        for item in group.get("items", []):
            layer = item.get("layer", "<unknown>")
            if layer == "kiro-agent-defaults":
                continue
            uri = item.get("readFrom", {}).get("uri", "")
            raw_path = file_uri_to_path(uri)
            resolved_target = None
            entry_in_parent = None
            if raw_path is not None:
                try:
                    resolved_target = raw_path.resolve(strict=True)
                    parent_real = raw_path.parent.resolve(strict=True)
                    entry_in_parent = parent_real / raw_path.name
                except OSError:
                    resolved_target = None
                    entry_in_parent = None
            if rtype == "agent" and layer == "user-local" and resolved_target == expected_agent:
                if item.get("standing", {}).get("kind") != "active":
                    raise IntegrityError("driver agent profile is not active in configuration dump")
                saw_agent = True
                continue
            if rtype == "steering" and layer == "user-local" and expected_rules and resolved_target == expected_rules:
                continue
            if (
                rtype == "steering"
                and layer == "workspace"
                and raw_path is not None
                and raw_path.name == REPO_STEERING_FILENAME
                and entry_in_parent in allowed_repo_docs
                and resolved_target is not None
                and resolved_target.is_file()
                and is_strictly_within_workspace(resolved_target, ws_real)
            ):
                val = item.get("value")
                if not isinstance(val, dict) or "uri" not in val or val["uri"] == uri:
                    continue
            raise IntegrityError(
                f"unexpected {rtype} resource {item.get('krn')!r} from layer {layer!r} (uri={uri!r}); "
                "workspace steering is admitted only for AGENTS.md files tracked in the last jj snapshot "
                "(or git index), so a newly created or renamed AGENTS.md must be snapshotted/committed first"
            )
    if not saw_agent:
        raise IntegrityError("driver agent profile missing from KIRO_DUMP_CONFIGURATION report")

    for setting in res.get("settings", []):
        krn = setting.get("krn", "")
        for contrib in setting.get("contributions", []):
            layer = contrib.get("layer", "")
            if layer in ("kiro-agent-defaults", "client-defaults", "session"):
                continue
            if layer == "kiro-service" and any(krn.startswith(p) for p in ALLOWED_SERVICE_PREFIXES):
                continue
            if layer == "user-synced" and krn == "krn:::setting/cloudMemory":
                continue
            if layer == "kiro-agent" and krn == "krn:::setting/knowledge":
                continue
            if layer == "client-connection" and krn == "krn:::setting/codeReview":
                continue
            raise IntegrityError(f"disallowed setting contribution {krn!r} from layer {layer!r}")


def write_bound(control_dir: Path, ws_key: str, session_id: str) -> None:
    write_private_json(control_dir / "bound-session.json", {"session_id": session_id, "workspace_key": ws_key})


def write_private_json(target: Path, value: dict) -> None:
    check_private_entry(target)
    tmp = target.with_name(f".{target.name}.{os.getpid()}.tmp")
    data = (json.dumps(value, indent=2) + "\n").encode()
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    try:
        os.fchmod(fd, 0o600)
        os.write(fd, data)
    finally:
        os.close(fd)
    os.replace(tmp, target)


def verify_post_handshake(manifest: dict, ws_key: str, session_id: str) -> None:
    control_dir = Path(manifest["control_dir"])
    messages = Path(manifest["kiro_home"]) / "sessions" / ws_key / session_id / "messages.jsonl"
    turn_starts = 0
    hook_blocked = False
    if messages.is_file():
        for line in messages.read_text(errors="replace").splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            payload = row.get("payload", {})
            kind = payload.get("type")
            if kind == "turn_start":
                turn_starts += 1
            elif (
                kind == "ContextualHookInvoked"
                and payload.get("name") == "boss-UserPromptSubmit"
                and payload.get("exitCode") == 2
            ):
                hook_blocked = True

    baseline = int(manifest.get("baseline_turn_starts", 0))
    if turn_starts > baseline:
        raise IntegrityError(
            f"check line started a model turn (turn_starts={turn_starts}, baseline={baseline}) without being stopped by Boss's UserPromptSubmit hook"
        )

    att_path = control_dir / "kiro-handshake-attestation.json"
    if not att_path.is_file():
        raise PendingError("waiting for UserPromptSubmit check-line attestation")
    check_private_entry(att_path)
    try:
        att = json.loads(att_path.read_text())
    except ValueError as exc:
        raise PendingError("handshake attestation write in progress") from exc

    if not att.get("blocked") or att.get("hook_event_name") != "UserPromptSubmit":
        raise IntegrityError("invalid handshake attestation record")
    if att.get("session_id") != session_id:
        raise IntegrityError(
            f"UserPromptSubmit hook fired for session {att.get('session_id')!r}, expected bound session {session_id!r}"
        )
    if Path(att.get("cwd", "")).resolve() != Path(manifest["workspace_path"]).resolve():
        raise IntegrityError("UserPromptSubmit hook cwd differs from workspace")
    if not hook_blocked:
        raise PendingError("waiting for ContextualHookInvoked exitCode=2 record in messages.jsonl")


def verify_first_turn(manifest, ws_key, session_id):
    messages = Path(manifest["kiro_home"]) / "sessions" / ws_key / session_id / "messages.jsonl"
    if not messages.is_file():
        raise PendingError("waiting for messages.jsonl")
    baseline = int(manifest.get("baseline_turn_starts", 0))
    starts = 0
    progressed = False
    for line in messages.read_text(errors="replace").splitlines():
        try:
            payload = json.loads(line).get("payload", {})
        except ValueError:
            continue
        kind = payload.get("type")
        if kind == "turn_start":
            starts += 1
        elif starts > baseline and kind in ("assistant", "tool_call", "usage_summary", "turn_end"):
            progressed = True
    if starts <= baseline:
        # The brief was pasted after post-handshake cleared any earlier
        # rejection, so a recorded one is Boss's prompt hook refusing it.
        # Kiro shows only "See the hook output for details"; carry the hook's
        # own output into the launch failure instead of waiting it out.
        diagnostic = Path(manifest["control_dir"]) / "prompt-rejection.json"
        try:
            check_private_entry(diagnostic)
            rejection = json.loads(diagnostic.read_text()).get("reason")
        except (OSError, ValueError):
            rejection = None
        if rejection:
            raise IntegrityError(f"Boss's UserPromptSubmit hook rejected the initial brief: {rejection}")
        raise PendingError("waiting for first turn_start")
    if manifest.get("resume_session_id"):
        return
    path = Path(manifest["control_dir"]) / "kiro-session-start-attestation.json"
    if not path.is_file():
        if progressed:
            raise IntegrityError("SessionStart hook did not fire during the first turn")
        raise PendingError("waiting for SessionStart hook attestation")
    check_private_entry(path)
    try:
        att = json.loads(path.read_text())
    except ValueError as exc:
        raise PendingError("SessionStart attestation write in progress") from exc
    if att.get("hook_event_name") != "SessionStart" or att.get("session_id") != session_id:
        raise IntegrityError("SessionStart hook does not match bound session")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--phase", choices=("pre-handshake", "post-handshake", "first-turn"), required=True)
    parser.add_argument("manifest", type=Path)
    args = parser.parse_args()
    try:
        check_private_entry(args.manifest)
        manifest = json.loads(args.manifest.read_text())
        verify_digests_and_profile(manifest)
        verify_on_disk_scopes(manifest)
        ws_key, session_id = verify_session_and_logs(manifest)
        verify_dump(manifest, session_id)
        write_bound(Path(manifest["control_dir"]), ws_key, session_id)
        if args.phase == "first-turn":
            verify_first_turn(manifest, ws_key, session_id)
        if args.phase == "post-handshake":
            verify_post_handshake(manifest, ws_key, session_id)
            (Path(manifest["control_dir"]) / "prompt-rejection.json").unlink(missing_ok=True)
            # The launcher is now running and about to release its brief.
            # Planning alone must never reopen a stopped session's admission.
            control = Path(manifest["control_dir"])
            lock_fd = os.open(control / "input-admission.lock", os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
            with os.fdopen(lock_fd, "r+") as lock:
                fcntl.flock(lock, fcntl.LOCK_EX)
                path = control / "input-admission.json"
                with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW)) as source:
                    state = json.load(source)
                if state.get("interrupting"):
                    raise IntegrityError("cannot resume an unsettled interrupt")
                expected_admitted = manifest.get("baseline_admitted_turns", manifest["baseline_turn_starts"])
                if manifest.get("resume_session_id") and state["admitted"] != expected_admitted:
                    raise IntegrityError("cannot resume pending native admission")
                prompt = (control / "initial-prompt.txt").read_text().strip()
                digest = "sha256:" + hashlib.sha256(prompt.encode()).hexdigest()
                state["stopped"] = False
                state["permitted"] = digest
                state["reserved_digest"] = digest
                state["deadline_ms"] = int(time.time() * 1000) + 45000
                write_private_json(path, state)
        return 0
    except PendingError as pending:
        sys.stderr.write(f"{pending}\n")
        return EX_TEMPFAIL
    except Exception as error:
        sys.stderr.write(f"{error}\n")
        return 1


if __name__ == "__main__":
    sys.exit(main())
"#;

/// Render the standalone verifier with the same shell-guard identity used by
/// the Rust renderer and validator.
pub fn render_integrity_check_script() -> String {
    let rendered = KIRO_INTEGRITY_CHECK_PY_TEMPLATE.replace(
        "# KIRO_SHELL_GUARD_CONSTANTS_FRAGMENT",
        &format!(
            "{}\n{}",
            super::profile::render_shell_guard_constants_py(),
            super::compaction::verifier_constants()
        ),
    );
    debug_assert!(!rendered.contains("KIRO_SHELL_GUARD_CONSTANTS_FRAGMENT"));
    rendered
}
