//! Installed vs running coordinator binary comparison, and the production
//! session directory.

use std::path::PathBuf;

use anyhow::{Result, anyhow};

use crate::work::CoordinatorTmuxRecord;

/// Compare two `claude --version` strings as dotted numeric tuples (e.g.
/// `"2.1.237"`). `true` only when both parse in that shape and `installed`
/// is strictly greater component-wise — an unparseable, equal, or older
/// version returns `false` rather than guessing which way a mismatched
/// shape should be read.
pub(super) fn is_strictly_newer(installed: &str, running: &str) -> bool {
    fn parts(v: &str) -> Option<Vec<u64>> {
        v.split('.').map(|p| p.parse::<u64>().ok()).collect()
    }
    match (parts(installed), parts(running)) {
        (Some(installed), Some(running)) => installed > running,
        _ => false,
    }
}

/// The installed `claude` version, but only when it is confidently newer
/// than the one this coordinator session actually launched with. `None`
/// covers "no update available", "can't tell" (no recorded launch version,
/// probe failed, either version unparseable) and a downgrade alike — the
/// caller must never distinguish those and must never render an "up to
/// date" state from this. Deliberately pure — `installed` is resolved by
/// the caller (see `probe_installed_claude_version`/[`super::ClaudeVersionProbe`]),
/// so this is directly testable without spawning a real process.
pub fn coordinator_update_available(record: &CoordinatorTmuxRecord, installed: Option<&str>) -> Option<String> {
    let running = record.launched_claude_version.as_deref()?;
    let installed = installed?;
    is_strictly_newer(installed, running).then_some(installed.to_owned())
}

/// Resolve the production coordinator session directory under Application
/// Support. Callers pass the result into lifecycle helpers so tests can
/// inject a prepared temporary directory instead.
pub fn coordinator_working_directory() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is required for the coordinator session"))?;
    Ok(PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("Boss")
        .join("boss-session"))
}
