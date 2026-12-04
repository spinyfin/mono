//! Admission bookkeeping for prompts held in Boss's existing probe queue.
//!
//! The UserPromptSubmit hook consumes one exact prompt permit. Closing that
//! permit during cancellation also rejects text left in Kiro's native queue;
//! admissions that already passed the hook must acquire a native turn boundary.

use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::ensure;
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use serde::{Deserialize, Serialize};

pub(super) const INPUT_STATE: &str = "input-admission.json";

#[derive(Default, Serialize, Deserialize)]
pub(super) struct InputAdmission {
    pub admitted: u64,
    pub permitted: Option<String>,
    pub interrupting: bool,
    pub stopped: bool,
}

pub(super) fn update<T>(control: &Path, f: impl FnOnce(&mut InputAdmission) -> anyhow::Result<T>) -> anyhow::Result<T> {
    super::home::check_private_entry(control)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(control.join("input-admission.lock"))?;
    lock.lock()?;
    let path = control.join(INPUT_STATE);
    super::home::check_private_entry(&path)?;
    let mut state: InputAdmission = serde_json::from_slice(&fs::read(&path)?)?;
    let result = f(&mut state)?;
    write_blob_atomic_with_mode(&path, &serde_json::to_vec(&state)?, 0o600)?;
    Ok(result)
}

pub(super) fn initialize(control: &Path, text: &str) -> anyhow::Result<()> {
    let path = control.join(INPUT_STATE);
    ensure!(
        !path.exists(),
        "Kiro admission state already exists; resume the explicit session instead of reprovisioning"
    );
    write_blob_atomic_with_mode(
        &path,
        &serde_json::to_vec(&InputAdmission {
            permitted: Some(prompt_digest(text)),
            ..InputAdmission::default()
        })?,
        0o600,
    )?;
    Ok(())
}

pub(super) fn prompt_digest(text: &str) -> String {
    sha256_hex_prefixed(text.trim().as_bytes())
}
