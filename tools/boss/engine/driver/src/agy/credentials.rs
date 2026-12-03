//! Authentication admission and metadata-only evidence for isolated homes.
//!
//! Credentials are live through the login-keychain bridge, never copied. A
//! successful probe cannot guarantee the next process can authenticate: the
//! vendor can remove the shared item after a concurrent refresh/save failure.
//! Require the pane's own authentication evidence before delivering its brief.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use anyhow::{Context, bail};
use serde_json::{Value, json};

use crate::scoped_home::LOGIN_KEYCHAIN_LEAF;

pub(super) const AUTHENTICATED: &str = "ChainedAuth: authenticated via";
pub(super) const ERROR_PREFIX: &str = "agy credentials missing or invalid in worker home";

/// Inspect only the bridge, never the contents or items in the keychain.
pub(super) fn validate_bridge(home: &Path, source: Option<&Path>) -> anyhow::Result<()> {
    let source = source.with_context(|| format!("{ERROR_PREFIX}: host login keychain is missing"))?;
    let bridge = home.join(LOGIN_KEYCHAIN_LEAF);
    let target = fs::read_link(&bridge)
        .with_context(|| format!("{ERROR_PREFIX}: login keychain bridge is missing or is not a symlink"))?;
    if target != source {
        bail!("{ERROR_PREFIX}: login keychain bridge points to a different host store");
    }
    let metadata = fs::metadata(&bridge)
        .with_context(|| format!("{ERROR_PREFIX}: login keychain bridge target is unavailable"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        bail!("{ERROR_PREFIX}: login keychain bridge target is not a nonempty regular file");
    }
    Ok(())
}

/// The CLI's log is the evidence; never include raw probe output in an error.
pub(super) fn verify_probe(status: std::process::ExitStatus, log: &str) -> anyhow::Result<()> {
    if !status.success() {
        bail!("{ERROR_PREFIX}: agy models authentication check failed ({status}); see control/agy-models-probe.log");
    }
    if !log.lines().any(|line| line.contains(AUTHENTICATED)) {
        bail!(
            "{ERROR_PREFIX}: agy models exited successfully without authentication evidence; see control/agy-models-probe.log"
        );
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
