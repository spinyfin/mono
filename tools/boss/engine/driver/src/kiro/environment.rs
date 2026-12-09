//! Process environment, compatible-version preflight, and remote-host admission gate for Kiro.
//!
//! Admits `kiro-cli` on the same major version and at or above `3.8.1`, with
//! `KAS` on the same major version and at or above `0.66.145`, on a local Mac.
//! Remote hosts fail admission explicitly before any executable lookup.
//! Never invoke `kiro-cli update`; disable background updates via both
//! `<KIRO_HOME>/settings/cli.json` (`{"app.disableAutoupdates": true}`) and
//! `KIRO_NO_AUTO_UPDATE=1`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, bail};
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use serde::{Deserialize, Serialize};

use super::classify_error::{KiroPreflightError, classify_preflight_output};
use crate::EnvDirective;
use crate::scoped_home::{HostToolPaths, nonempty_env, worker_tool_path_directive};

/// Minimum qualified Kiro CLI version (floor; same major version at or above this is admitted).
pub const ADMITTED_KIRO_CLI_VERSION: &str = "3.8.1";

/// Minimum qualified Kiro Agent Server (KAS) version (floor; same major version at or above this is admitted),
/// verified from `kiro.log`.
pub const ADMITTED_KAS_VERSION: &str = "0.66.145";

/// Qualified floor `customUserAgent` prefix in `kiro.log` (`userAgent.gate.decided`).
pub const ADMITTED_USER_AGENT_PREFIX: &str = "KiroCLI/3.8.1 KAS/0.66.145";

/// Override path for the `kiro-cli` executable in tests and local setups.
pub const KIRO_BIN_ENV: &str = "BOSS_KIRO_BIN";

/// Skip live `--version` execution in layout-only unit tests. Never set in production.
pub const KIRO_SKIP_BINARY_ASSERT_ENV: &str = "BOSS_KIRO_SKIP_BINARY_ASSERT";

/// Skip live `whoami` preflight in layout-only unit tests. Never set in production.
pub const KIRO_SKIP_AUTH_PROBE_ENV: &str = "BOSS_KIRO_SKIP_AUTH_PROBE";

/// Environment belt-and-suspenders switch alongside `app.disableAutoupdates: true`.
pub const DISABLE_AUTO_UPDATE_ENV: &str = "KIRO_NO_AUTO_UPDATE";
pub const DISABLE_AUTO_UPDATE_VALUE: &str = "1";

/// Bounded wall-clock timeout for `kiro-cli --version`.
pub const KIRO_VERSION_TIMEOUT: Duration = Duration::from_secs(15);

/// Bounded wall-clock timeout for `kiro-cli whoami --format json`.
pub const KIRO_AUTH_PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Exact configuration-injection and endpoint-override variables forbidden from reaching Kiro.
pub const FORBIDDEN_KIRO_ENV_VARS: &[&str] = &[
    "KIRO_DEFAULT_SETTINGS",
    "KIRO_DEFAULT_SETTINGS_SKIP_OWNER_CHECK",
    "KIRO_ENABLED_FEATURES",
    "KIRO_ROLLOUT_FEATURES",
    "KIRO_AGENT_ENGINE",
    "KIRO_AGENT_CONFIG_DIR",
    "KIRO_DATA_DIR",
    "KIRO_DAEMON_DIR",
    "KIRO_COMPOSITE_STORAGE_ROOT",
    "KIRO_KAS_SERVER_PATH",
    "KIRO_KAS_NODE_PATH",
    "KAS_BUNDLE_PATH",
    "KIRO_SKIP_BINARY_PINNING",
    "KIRO_CHAT_SHELL",
    "KIRO_TRUST_CLASSIFIER_MODE",
    "KIRO_TRUST_CLASSIFIER_SHADOW",
    "CLOUD_CONFIG_ENDPOINT",
    "KIRO_REMOTE_SESSIONS_ENDPOINT",
    "GLOBAL_ENV_FILE",
    "ASBX_KIRO_MANDATORY_MCPS",
    "KIRO_API_KEY",
    "KIRO_MACHINE_TOKEN",
    "KIRO_AUTH_PORTAL_URL",
];

/// Host `kiro-cli` could not be resolved. Mirrors `AgyNotInstalled` while
/// retaining the typed [`KiroPreflightError`] as its error `source()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KiroNotInstalled(pub KiroPreflightError);

impl std::fmt::Display for KiroNotInstalled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for KiroNotInstalled {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Recorded executable identity stored in runtime state and the integrity manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct KiroBinaryIdentity {
    pub executable_path: PathBuf,
    pub cli_version: String,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Fail admission on remote worker hosts with an explicit not-supported reason,
/// before any binary lookup or filesystem probe can produce a missing-binary error.
pub fn refuse_remote_host(is_remote: bool, context: &str) -> Result<(), KiroPreflightError> {
    if is_remote {
        return Err(KiroPreflightError::remote_not_supported(context));
    }
    Ok(())
}

pub fn skip_binary_assert() -> bool {
    crate::scoped_home::env_flag(KIRO_SKIP_BINARY_ASSERT_ENV)
}

pub fn skip_auth_probe() -> bool {
    crate::scoped_home::env_flag(KIRO_SKIP_AUTH_PROBE_ENV)
}

pub fn run_kiro_bounded(command: &mut Command, timeout: Duration) -> anyhow::Result<std::process::Output> {
    crate::bounded_command::run_bounded_as(command, timeout, "Kiro preflight command failed")
}

/// Parse `kiro-cli --version` output (e.g. `"kiro-cli 3.8.1"`).
pub fn parse_kiro_cli_version(raw: &str) -> Result<String, KiroPreflightError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(KiroPreflightError::unsupported_version("<empty --version output>"));
    }
    let version = if let Some(rest) = trimmed.strip_prefix("kiro-cli ") {
        rest.split_whitespace().next().unwrap_or("")
    } else {
        trimmed
            .split_whitespace()
            .find(|part| part.chars().next().is_some_and(|c| c.is_ascii_digit()))
            .unwrap_or(trimmed)
    };
    let clean = version.trim().trim_start_matches('v');
    if clean.is_empty() {
        return Err(KiroPreflightError::unsupported_version(trimmed));
    }
    Ok(clean.to_owned())
}

fn parse_version_triplet(version: &str) -> Option<(u64, u64, u64)> {
    let mut parts = version.split('.');
    let major_str = parts.next()?;
    let minor_str = parts.next()?;
    let patch_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if [major_str, minor_str, patch_str]
        .iter()
        .any(|part| part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Some((
        major_str.parse().ok()?,
        minor_str.parse().ok()?,
        patch_str.parse().ok()?,
    ))
}

/// Return `true` when `observed` shares `floor`'s major version and is at or above `floor`.
/// Unparseable versions always return `false`.
pub fn is_compatible_version(observed: &str, floor: &str) -> bool {
    match (parse_version_triplet(observed), parse_version_triplet(floor)) {
        (Some(obs), Some(min)) => obs.0 == min.0 && obs >= min,
        _ => false,
    }
}

/// Verify that `observed` shares the major version of [`ADMITTED_KIRO_CLI_VERSION`] (`3.8.1`)
/// and is at or above it.
pub fn verify_admitted_cli_version(observed: &str) -> Result<(), KiroPreflightError> {
    if !is_compatible_version(observed, ADMITTED_KIRO_CLI_VERSION) {
        return Err(KiroPreflightError::unsupported_version(format!("kiro-cli {observed}")));
    }
    Ok(())
}

/// Extract and validate `(cli_version, kas_version)` from `kiro.log` (`userAgent.gate.decided`).
///
/// Returns `Ok(None)` when the log has not reached `userAgent.gate.decided` yet,
/// `Ok(Some((cli, kas)))` when both share the major version of and are at or above
/// [`ADMITTED_KIRO_CLI_VERSION`] (`3.8.1`) and [`ADMITTED_KAS_VERSION`] (`0.66.145`), and
/// `Err(KiroPreflightError)` (`UnsupportedVersion`) on any other or unparseable version.
pub fn verify_kas_version_in_log(log: &str) -> Result<Option<(String, String)>, KiroPreflightError> {
    let mut found = None;
    for line in log.lines() {
        if !line.contains("userAgent.gate.decided") {
            continue;
        }
        let haystack = serde_json::from_str::<serde_json::Value>(line)
            .ok()
            .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(str::to_owned))
            .unwrap_or_else(|| line.to_owned());
        let Some(cli_idx) = haystack.find("KiroCLI/") else {
            return Err(KiroPreflightError::unsupported_version(format!(
                "malformed userAgent.gate.decided line (missing KiroCLI/): {}",
                haystack.trim()
            )));
        };
        let after_cli = &haystack[cli_idx + "KiroCLI/".len()..];
        let cli_ver = after_cli
            .split(|c: char| c.is_whitespace() || c == '"' || c == '\\')
            .next()
            .unwrap_or("");
        let Some(kas_idx) = after_cli.find("KAS/") else {
            return Err(KiroPreflightError::unsupported_version(format!(
                "malformed userAgent.gate.decided line (missing KAS/): {}",
                haystack.trim()
            )));
        };
        let after_kas = &after_cli[kas_idx + "KAS/".len()..];
        let kas_ver = after_kas
            .split(|c: char| c.is_whitespace() || c == '"' || c == '\\')
            .next()
            .unwrap_or("");
        if !is_compatible_version(cli_ver, ADMITTED_KIRO_CLI_VERSION)
            || !is_compatible_version(kas_ver, ADMITTED_KAS_VERSION)
        {
            return Err(KiroPreflightError::unsupported_version(format!(
                "KiroCLI/{cli_ver} KAS/{kas_ver}"
            )));
        }
        found = Some((cli_ver.to_owned(), kas_ver.to_owned()));
    }
    Ok(found)
}

/// Resolve an absolute `kiro-cli` executable path without invoking `kiro-cli update`.
pub fn resolve_kiro_executable() -> Result<PathBuf, KiroPreflightError> {
    if let Some(override_path) = nonempty_env(KIRO_BIN_ENV) {
        if !override_path.is_absolute() {
            return Err(KiroPreflightError::binary_missing(format!(
                "{KIRO_BIN_ENV}={} must be an absolute path",
                override_path.display()
            )));
        }
        return validate_executable_file(&override_path);
    }

    let mut candidates = Vec::new();
    if let Some(home) = nonempty_env("HOME") {
        candidates.push(home.join(".local/bin/kiro-cli"));
    }
    candidates.extend([
        PathBuf::from("/opt/homebrew/bin/kiro-cli"),
        PathBuf::from("/usr/local/bin/kiro-cli"),
    ]);
    if let Ok(output) = Command::new("/usr/bin/which").arg("kiro-cli").output()
        && output.status.success()
    {
        let found = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !found.is_empty() {
            candidates.insert(0, PathBuf::from(found));
        }
    }

    for candidate in candidates {
        if candidate.is_absolute() && candidate.is_file() {
            return validate_executable_file(&candidate);
        }
    }

    Err(KiroPreflightError::binary_missing(
        "no executable kiro-cli found in PATH, ~/.local/bin/kiro-cli, /opt/homebrew/bin/kiro-cli, or /usr/local/bin/kiro-cli",
    ))
}

fn validate_executable_file(path: &Path) -> Result<PathBuf, KiroPreflightError> {
    let canonical = fs::canonicalize(path)
        .map_err(|err| KiroPreflightError::binary_missing(format!("{} ({err})", path.display())))?;
    let meta = fs::metadata(&canonical)
        .map_err(|err| KiroPreflightError::binary_missing(format!("{} ({err})", canonical.display())))?;
    if !meta.is_file() {
        return Err(KiroPreflightError::binary_missing(format!(
            "{} is not a regular file",
            canonical.display()
        )));
    }
    if meta.permissions().mode() & 0o111 == 0 {
        return Err(KiroPreflightError::binary_missing(format!(
            "{} is not executable",
            canonical.display()
        )));
    }
    Ok(canonical)
}

/// Resolve `kiro-cli`, hash its bytes, and verify `--version` is compatible with `3.8.1`.
pub fn qualify_kiro_binary(probe_scratch_dir: &Path) -> anyhow::Result<KiroBinaryIdentity> {
    let executable = resolve_kiro_executable().map_err(|err| {
        if err.kind == super::classify_error::KiroPreflightFailureKind::BinaryMissing {
            anyhow::Error::new(KiroNotInstalled(err))
        } else {
            anyhow::Error::new(err)
        }
    })?;
    let bytes = fs::read(&executable)
        .with_context(|| format!("reading kiro-cli executable {} for identity hash", executable.display()))?;
    let sha256 = sha256_hex_prefixed(&bytes);
    let size_bytes = bytes.len() as u64;

    let cli_version = if skip_binary_assert() {
        ADMITTED_KIRO_CLI_VERSION.to_owned()
    } else {
        read_and_verify_cli_version(&executable, probe_scratch_dir)?
    };

    // Re-check file size/hash stability across the version probe so a concurrent binary replacement fails closed.
    let after_bytes = fs::read(&executable).with_context(|| {
        format!(
            "re-reading kiro-cli executable {} after version check",
            executable.display()
        )
    })?;
    if sha256_hex_prefixed(&after_bytes) != sha256 {
        bail!(
            "kiro-cli binary {} changed during preflight qualification; refusing launch",
            executable.display()
        );
    }

    Ok(KiroBinaryIdentity {
        executable_path: executable,
        cli_version,
        sha256,
        size_bytes,
    })
}

fn read_and_verify_cli_version(executable: &Path, probe_scratch_dir: &Path) -> anyhow::Result<String> {
    let probe_home = probe_scratch_dir.join(format!(
        ".version-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    let probe_kiro_home = probe_home.join("kiro-home");
    let probe_tmp = probe_home.join("tmp");
    fs::create_dir_all(probe_kiro_home.join("settings"))?;
    fs::create_dir_all(&probe_tmp)?;
    fs::write(
        probe_kiro_home.join("settings/cli.json"),
        super::profile::CLI_SETTINGS_JSON,
    )?;

    let path_val = std::env::var_os("PATH")
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/usr/bin:/bin:/usr/sbin:/sbin".into());
    let mut command = Command::new(executable);
    command
        .env_clear()
        .env("HOME", &probe_home)
        .env("KIRO_HOME", &probe_kiro_home)
        .env(DISABLE_AUTO_UPDATE_ENV, DISABLE_AUTO_UPDATE_VALUE)
        .env("PATH", path_val)
        .env("TMPDIR", &probe_tmp)
        .arg("--version");
    let output = run_kiro_bounded(&mut command, KIRO_VERSION_TIMEOUT);
    let _ = fs::remove_dir_all(&probe_home);
    let output = output.map_err(|err| KiroPreflightError::network_failure(format!("{err:#}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(KiroPreflightError::unsupported_version(format!(
            "`{} --version` exited {}: {} {}",
            executable.display(),
            output.status,
            stdout.trim(),
            stderr.trim()
        ))
        .into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let observed = parse_kiro_cli_version(&stdout)?;
    verify_admitted_cli_version(&observed)?;
    Ok(observed)
}

/// Verify an active login via `kiro-cli whoami --format json` without ever opening a browser
/// or logging credential/account payloads.
pub(crate) fn verify_authenticated_preflight(environment: &KiroProcessEnvironment) -> anyhow::Result<()> {
    if skip_auth_probe() {
        return Ok(());
    }
    let mut command = Command::new(environment.kiro_binary());
    environment.apply_allowlisted_to_command(&mut command);
    command.args(["whoami", "--format", "json"]);
    let output = run_kiro_bounded(&mut command, KIRO_AUTH_PROBE_TIMEOUT).map_err(|err| {
        KiroPreflightError::network_failure(format!("`kiro-cli whoami` timed out or failed: {err:#}"))
    })?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        // Never include raw stdout (which could carry partial account metadata); classify stderr + shape only.
        let combined = if stdout.contains("\"account\":null") || stdout.contains("\"account\": null") {
            format!("{stderr}\n{{\"account\":null}}")
        } else {
            stderr.into_owned()
        };
        return Err(classify_preflight_output(&combined).into());
    }
    let parsed: serde_json::Value = serde_json::from_str(&stdout)
        .map_err(|_| KiroPreflightError::login_missing("`kiro-cli whoami --format json` returned non-JSON output"))?;
    let has_identity = match parsed.get("account") {
        Some(serde_json::Value::Null) => false,
        Some(_) => true,
        None => parsed.as_object().is_some_and(|obj| !obj.is_empty()),
    };
    if !has_identity {
        return Err(KiroPreflightError::login_missing("`kiro-cli whoami` reported no signed-in account").into());
    }
    Ok(())
}

/// Sanitized per-run process environment for Kiro.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct KiroProcessEnvironment {
    process_home: PathBuf,
    kiro_home: PathBuf,
    runtime_dir: PathBuf,
    dump_dir: PathBuf,
    tmp_dir: PathBuf,
    host_tools: HostToolPaths,
    kiro_binary: PathBuf,
}

impl KiroProcessEnvironment {
    pub fn resolve(
        process_home: &Path,
        kiro_home: &Path,
        runtime_dir: &Path,
        dump_dir: &Path,
        tmp_dir: &Path,
        kiro_binary: PathBuf,
    ) -> anyhow::Result<Self> {
        Ok(Self::builder()
            .process_home(process_home.to_path_buf())
            .kiro_home(kiro_home.to_path_buf())
            .runtime_dir(runtime_dir.to_path_buf())
            .dump_dir(dump_dir.to_path_buf())
            .tmp_dir(tmp_dir.to_path_buf())
            .host_tools(HostToolPaths::resolve().context("resolving host tool paths for scoped Kiro HOME")?)
            .kiro_binary(kiro_binary)
            .build())
    }

    pub fn kiro_binary(&self) -> &Path {
        &self.kiro_binary
    }

    pub fn provision_home_delegates(&self) -> anyhow::Result<()> {
        self.host_tools.provision_into(&self.process_home)
    }

    /// Pane environment directives: unsets every known injection variable and
    /// exports the scoped `HOME`, `KIRO_HOME`, configuration-dump and tool paths.
    /// In addition, `kiro-exec.py` applies a strict allow-list right before
    /// `execv`, stripping wildcard families (`KIRO_FEATURE_*`, `KIRO_TEST_*`, `Q_*`).
    pub fn directives(&self) -> Vec<EnvDirective> {
        let mut directives: Vec<EnvDirective> = FORBIDDEN_KIRO_ENV_VARS
            .iter()
            .map(|name| EnvDirective::Unset((*name).to_owned()))
            .collect();
        directives.extend([
            EnvDirective::Set("HOME".to_owned(), self.process_home.display().to_string()),
            EnvDirective::Set("KIRO_HOME".to_owned(), self.kiro_home.display().to_string()),
            EnvDirective::Set("KIRO_RUNTIME_DIR".to_owned(), self.runtime_dir.display().to_string()),
            EnvDirective::Set(DISABLE_AUTO_UPDATE_ENV.to_owned(), DISABLE_AUTO_UPDATE_VALUE.to_owned()),
            EnvDirective::Set("KIRO_LOG_LEVEL".to_owned(), "debug".to_owned()),
            EnvDirective::Set("KIRO_DUMP_CONFIGURATION".to_owned(), "1".to_owned()),
            EnvDirective::Set(
                "KIRO_DUMP_CONFIGURATION_DIR".to_owned(),
                self.dump_dir.display().to_string(),
            ),
            EnvDirective::Set("TMPDIR".to_owned(), self.tmp_dir.display().to_string()),
        ]);
        directives.extend(self.host_tools.env_directives());
        if let Some(tool_path) = worker_tool_path_directive() {
            directives.push(tool_path);
        }
        directives
    }

    /// Apply a strict `env_clear()` allow-list to a direct Rust `Command`.
    pub fn apply_allowlisted_to_command(&self, command: &mut Command) {
        command.env_clear();
        for pass in ["PATH", "USER", "LOGNAME", "LANG", "LC_ALL", "SSH_AUTH_SOCK"] {
            if let Ok(val) = std::env::var(pass)
                && !val.is_empty()
            {
                command.env(pass, val);
            }
        }
        command.env("TERM", "xterm-256color");
        for directive in self.directives() {
            match directive {
                EnvDirective::Set(key, value) => {
                    command.env(key, value);
                }
                EnvDirective::Unset(key) => {
                    command.env_remove(key);
                }
            }
        }
    }
}

/// Self-contained allow-list exec wrapper written to `<control_dir>/kiro-exec.py`
/// and hashed into `kiro-integrity-manifest.json`.
///
/// Strips every variable outside the explicit allow-list (including wildcard
/// families `KIRO_FEATURE_*`, `KIRO_TEST_*`, `Q_*`, `KAS_*`, `ASBX_*` that a
/// login shell's rc file might introduce) and `execv`s `kiro-cli` in place.
pub const KIRO_EXEC_SCRIPT: &str = r#"#!/usr/bin/env python3
"""Strict allow-list environment wrapper for kiro-cli."""

import os
import sys

EXACT_ALLOWED = frozenset({
    "HOME",
    "PATH",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TERM",
    "LANG",
    "LC_ALL",
    "COLORTERM",
    "NO_COLOR",
    "SSH_AUTH_SOCK",
    "KIRO_HOME",
    "KIRO_RUNTIME_DIR",
    "KIRO_NO_AUTO_UPDATE",
    "KIRO_LOG_LEVEL",
    "KIRO_DUMP_CONFIGURATION",
    "KIRO_DUMP_CONFIGURATION_DIR",
    "GH_CONFIG_DIR",
    "CUBE_DATA_DIR",
    "CUBE_CONFIG_DIR",
    "CUBE_BIN",
    "JJ_CONFIG",
    "GIT_CONFIG_GLOBAL",
    "XDG_CACHE_HOME",
    "REPOBIN_CACHE_DIR",
    "BAZELISK_HOME",
    "CHECKLEFT_BIN",
})

ALLOWED_PREFIXES = ("BOSS_",)


def main():
    argv = sys.argv[1:]
    if not argv:
        raise SystemExit("kiro-exec: missing executable")
    clean = {}
    for key, value in os.environ.items():
        if key in EXACT_ALLOWED or key.startswith(ALLOWED_PREFIXES):
            clean[key] = value
    clean.setdefault("TERM", "xterm-256color")
    os.execve(argv[0], argv, clean)


if __name__ == "__main__":
    main()
"#;
