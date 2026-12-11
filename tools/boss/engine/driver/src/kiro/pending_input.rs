//! Admission bookkeeping for prompts held in Boss's existing probe queue.
//!
//! Engine input consumes one exact prompt permit; unreserved pane input is
//! human steering. Closing admission during cancellation rejects native input;
//! admissions that already passed the hook must acquire a native turn boundary.

use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use anyhow::ensure;
use boss_engine_codex_hook_trust::sha256_hex_prefixed;
use boss_engine_utils::atomic_blob::write_blob_atomic_with_mode;
use serde::{Deserialize, Serialize};

pub(super) const INPUT_STATE: &str = "input-admission.json";

#[derive(Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct InputAdmission {
    pub admitted: u64,
    pub permitted: Option<String>,
    pub interrupting: bool,
    pub stopped: bool,
    #[serde(default)]
    pub deadline_ms: Option<i64>,
    #[serde(default)]
    pub reserved_digest: Option<String>,
    #[serde(default)]
    pub rejection: Option<String>,
    #[serde(default)]
    #[builder(default)]
    pub engine_digests: BTreeSet<String>,
}

pub(super) fn update<T>(control: &Path, f: impl FnOnce(&mut InputAdmission) -> anyhow::Result<T>) -> anyhow::Result<T> {
    with_state(control, true, f)
}

pub(super) fn inspect<T>(control: &Path, f: impl FnOnce(&InputAdmission) -> anyhow::Result<T>) -> anyhow::Result<T> {
    with_state(control, false, |state| f(state))
}

fn with_state<T>(
    control: &Path,
    write: bool,
    f: impl FnOnce(&mut InputAdmission) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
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
    if write {
        write_blob_atomic_with_mode(&path, &serde_json::to_vec(&state)?, 0o600)?;
    }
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
            engine_digests: BTreeSet::from([prompt_digest(text)]),
            ..InputAdmission::default()
        })?,
        0o600,
    )?;
    Ok(())
}

pub(super) fn prompt_digest(text: &str) -> String {
    sha256_hex_prefixed(text.trim().as_bytes())
}

/// Deadlines survive engine restarts; native turn_start completes admission.
pub(super) fn reserve(state: &mut InputAdmission, text: &str) {
    let digest = prompt_digest(text);
    state.engine_digests.insert(digest.clone());
    state.permitted = Some(digest.clone());
    state.reserved_digest = Some(digest);
    state.deadline_ms = Some(boss_engine_utils::epoch_time::now_epoch_ms() as i64 + 45_000);
    state.rejection = None;
}
