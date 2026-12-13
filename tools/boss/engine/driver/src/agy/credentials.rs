//! Authentication admission and metadata-only evidence for isolated homes.
//!
//! One on-demand owner refreshes the host credential under a cross-process lock.
//! Each run receives a private token file and forces the vendor's file-only
//! storage mode, including probes, quota queries and pane launches. Workers
//! never save or delete the host item, even when their refreshes coincide.
//!
//! The short-lived credential_owner.py helper alone reads the secret and writes
//! a mode-0600 seed. The engine sees only paths and exit status, never token bytes.
//! The owner keeps its fallback file if the vendor cannot save to the keychain;
//! no worker shares that file. The host-tool keychain bridge stays available for
//! other tools; agy authenticates only from its private token file.
//! External interactive agy sessions are outside this ownership protocol.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::DriverCredentialsUnavailable;
use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::scoped_home::LOGIN_KEYCHAIN_LEAF;

pub(crate) const AUTHENTICATED: &str = "ChainedAuth: authenticated via";
#[cfg(test)]
pub(super) const ERROR_PREFIX: &str = "agy credentials missing or invalid";
pub(super) const FILE_TOKEN_STORAGE: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
pub(super) const TOKEN_LEAF: &str = ".gemini/antigravity-cli/antigravity-oauth-token";
pub(super) const OWNER_HELPER_LEAF: &str = "credential-owner.py";
pub(super) const OWNER_SCRIPT: &str = include_str!("credential_owner.py");

/// Secret-free owner stages. Values must match credential_owner.py.
const OWNER_VENDOR: i32 = 3;
const OWNER_KEYCHAIN_ITEM: i32 = 4;
const OWNER_VALIDATE: i32 = 5;
const OWNER_ALIASED: i32 = 6;
const OWNER_DIR: i32 = 7;
const OWNER_LOCK: i32 = 8;

pub(super) fn validate_private_token(home: &Path) -> anyhow::Result<()> {
    let path = home.join(TOKEN_LEAF);
    super::home::check_private_entry(&path)?;
    let metadata = fs::metadata(&path)
        .with_context(|| DriverCredentialsUnavailable::new("agy", "private token seed is missing"))?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.mode() & 0o777 != 0o600 {
        bail!(DriverCredentialsUnavailable::new(
            "agy",
            "private token must be a nonempty mode-0600 regular file"
        ));
    }
    Ok(())
}

pub(super) fn seed(home: &Path, source: Option<&Path>, binary: &Path) -> anyhow::Result<()> {
    validate_bridge(home, source)?;
    let source = source.context("host login keychain")?;
    super::home::check_private_entry(&home.join(TOKEN_LEAF))?;
    // Layout/probe tests substitute only the credential provider; the real
    // owner protocol has independent subprocess concurrency tests.
    #[cfg(test)]
    if super::environment::skip_binary_assert() {
        return crate::initial_prompt::write_private(&home.join(TOKEN_LEAF), br#"{"refresh_token":"fixture-only"}"#);
    }
    let mut command = owner_command(home, source, binary)?;
    // Helper lifetime cap. Must cover a queued lock wait plus the caller's
    // own keychain read, vendor run, kill wait and publish. The helper skips
    // the vendor when the stored token is still far from expiry.
    let output = super::environment::run_agy_bounded(&mut command, std::time::Duration::from_secs(180))?;
    if !output.status.success() {
        bail!(owner_failure(output.status));
    }
    validate_private_token(home)
}

fn owner_command(home: &Path, source: &Path, binary: &Path) -> anyhow::Result<std::process::Command> {
    let helper = home.join(OWNER_HELPER_LEAF);
    super::home::check_private_entry(&helper)?;
    crate::initial_prompt::write_private(&helper, OWNER_SCRIPT.as_bytes())?;
    let mut command = std::process::Command::new("python3");
    command.arg("-I").arg(&helper).arg(binary).arg(source).arg(home);
    Ok(command)
}

fn owner_failure(status: std::process::ExitStatus) -> anyhow::Error {
    let detail = match status.code() {
        Some(OWNER_VENDOR) => "vendor refresh failed or timed out",
        Some(OWNER_KEYCHAIN_ITEM) => "host keychain item absent or unreadable",
        Some(OWNER_VALIDATE) => "token decode or validation failed",
        Some(OWNER_ALIASED) => "aliased credential path refused",
        Some(OWNER_DIR) => "owner directory or token file is not accessible",
        Some(OWNER_LOCK) => "host credential lock failed or timed out",
        _ => "credential owner could not refresh or seed private token",
    };
    let error: anyhow::Error = DriverCredentialsUnavailable::new("agy", format!("{detail} ({status})")).into();
    if matches!(status.code(), Some(OWNER_VENDOR | OWNER_DIR | OWNER_LOCK)) {
        error.context(AdmissionInconclusive)
    } else {
        error
    }
}

/// Inspect only the bridge, never the contents or items in the keychain.
pub(crate) fn validate_bridge(home: &Path, source: Option<&Path>) -> anyhow::Result<()> {
    let source = source.ok_or_else(|| DriverCredentialsUnavailable::new("agy", "host login keychain is missing"))?;
    let bridge = home.join(LOGIN_KEYCHAIN_LEAF);
    let target = fs::read_link(&bridge).map_err(|_| {
        DriverCredentialsUnavailable::new("agy", "login keychain bridge is missing or is not a symlink")
    })?;
    if target != source {
        bail!(DriverCredentialsUnavailable::new(
            "agy",
            "login keychain bridge points to a different host store"
        ));
    }
    let metadata = fs::metadata(&bridge).context(DriverCredentialsUnavailable::new(
        "agy",
        "login keychain bridge target is unavailable",
    ))?;
    if !metadata.is_file() || metadata.len() == 0 {
        bail!(DriverCredentialsUnavailable::new(
            "agy",
            "login keychain bridge target is not a nonempty regular file"
        ));
    }
    Ok(())
}

/// Marks launch credential failures that do not establish an admission refusal.
#[derive(Debug)]
pub(super) struct AdmissionInconclusive;

impl std::fmt::Display for AdmissionInconclusive {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("credential observation inconclusive")
    }
}

/// Only admission checks may downgrade transient observations; launches retain
/// DriverCredentialsUnavailable in the error chain for the credential hold.
pub(super) fn admission_result(result: anyhow::Result<()>) -> anyhow::Result<()> {
    result.map_err(|error| {
        if error.is::<AdmissionInconclusive>() {
            anyhow::anyhow!("{error:#}")
        } else {
            error
        }
    })
}

/// Explicit sign-out responses are definite refusals even with a nonzero exit.
pub(super) fn verify_probe_output(output: &std::process::Output, log: &str) -> anyhow::Result<()> {
    let signed_out = [&output.stdout, &output.stderr].iter().any(|bytes| {
        let text = String::from_utf8_lossy(bytes).to_ascii_lowercase();
        [
            "please sign in to view available models",
            "unauthenticated",
            "invalid_grant",
        ]
        .iter()
        .any(|marker| text.contains(marker))
    });
    if signed_out {
        return Err(DriverCredentialsUnavailable::new(
            "agy",
            "Sign in with agy on this host; the models probe reported a missing or expired login",
        )
        .into());
    }
    verify_probe(output.status, log)
}

/// The CLI's log is the evidence; never include raw probe output in an error.
pub(crate) fn verify_probe(status: std::process::ExitStatus, log: &str) -> anyhow::Result<()> {
    if !status.success() {
        return Err(anyhow::Error::new(DriverCredentialsUnavailable::new(
            "agy",
            format!("agy models failed ({status}); see control/agy-models-probe.log"),
        ))
        .context(AdmissionInconclusive));
    }
    if !log.lines().any(|line| line.contains(AUTHENTICATED)) {
        bail!(DriverCredentialsUnavailable::new(
            "agy",
            "agy models exited successfully without authentication evidence; see control/agy-models-probe.log"
        ));
    }
    Ok(())
}

/// Keep a bounded listing of private credential locations and the bridge.
/// Symlinked tool/config stores and transcript stores are never traversed.
/// No file is opened: even malformed fallback tokens are safe to inventory.
pub(super) fn record_inventory(home: &Path, control: &Path, phase: &str) -> anyhow::Result<()> {
    let mut entries = Vec::new();
    // Always capture the live store even when a private cache fills the listing.
    for relative in [LOGIN_KEYCHAIN_LEAF, ".gemini", ".config", "Library/Application Support"] {
        inventory_entry(home, Path::new(relative), 0, &mut entries);
    }
    let path = control.join(format!("credential-files-{phase}.json"));
    super::home::check_private_entry(control)?;
    super::home::check_private_entry(&path)?;
    fs::create_dir_all(control)?;
    crate::initial_prompt::write_private(
        &path,
        &serde_json::to_vec_pretty(&json!({
            "phase": phase,
            "captured_at_unix_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?.as_millis(),
            "entry_limit": 512,
            "entry_limit_reached": entries.len() >= 512,
            "depth_limit": 5,
            "entries": entries,
        }))?,
    )
}

fn inventory_entry(home: &Path, relative: &Path, depth: usize, entries: &mut Vec<Value>) {
    if entries.len() >= 512 {
        return;
    }
    if relative.ancestors().skip(1).any(|parent| {
        !parent.as_os_str().is_empty()
            && fs::symlink_metadata(home.join(parent)).is_ok_and(|metadata| metadata.is_symlink())
    }) {
        entries.push(json!({"path": relative, "error": "symlink ancestor; not traversed"}));
        return;
    }
    let path = home.join(relative);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) => {
            entries.push(json!({"path": relative, "error": format!("{:?}", error.kind())}));
            return;
        }
    };
    let mut entry = json!({
        "path": relative,
        "size": metadata.len(),
        "mtime_unix_seconds": metadata.mtime(),
        "mtime_nanoseconds": metadata.mtime_nsec(),
        "symlink": metadata.is_symlink(),
        "directory": metadata.is_dir(),
    });
    if relative == Path::new(LOGIN_KEYCHAIN_LEAF) {
        // Stat the one deliberate live credential delegate, without opening it.
        entry["target"] = match fs::metadata(&path) {
            Ok(target) => json!({"size": target.len(), "mtime_unix_seconds": target.mtime(),
                "mtime_nanoseconds": target.mtime_nsec()}),
            Err(error) => json!({"error": format!("{:?}", error.kind())}),
        };
    }
    entries.push(entry);
    if metadata.is_dir() && depth < 5 {
        match fs::read_dir(&path) {
            Ok(children) => {
                let mut names: Vec<_> = children.filter_map(Result::ok).map(|entry| entry.file_name()).collect();
                names.sort();
                for name in names {
                    // Legacy transcripts may be real directories, not links.
                    if name != "brain" && name != "conversations" {
                        inventory_entry(home, &relative.join(name), depth + 1, entries);
                    }
                }
            }
            Err(error) => entries.last_mut().unwrap()["listing_error"] = json!(format!("{:?}", error.kind())),
        }
    }
}

#[cfg(test)]
#[path = "credentials_tests.rs"]
mod tests;
