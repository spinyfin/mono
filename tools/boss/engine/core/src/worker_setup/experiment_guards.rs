//! Materialisation and settings wiring of the `ranged_reads` and
//! `ci_watch_guard` experiment guards.
//!
//! The scripts live in the driver crate ([`boss_engine_driver::experiment_guards`])
//! and this module owns how the engine lays them on disk (content-addressed
//! and write-once, exactly like the other guards) and layers their hook
//! entries onto a worker's settings file. Both only happen for a launch whose
//! [`LaunchOptions`] switched the guard on, so a control worker, a reviewer and
//! an engine with the experiments off write nothing and wire nothing. Split
//! out of `worker_setup` to keep that file under the repo's size cap.

use std::io;
use std::path::{Path, PathBuf};

use crate::driver::LaunchOptions;
use boss_engine_driver::experiment_guards::{
    CI_WATCH_GUARD_SCRIPT, CI_WATCH_GUARD_SCRIPT_NAME, ExperimentGuardScripts, READ_RANGE_GUARD_SCRIPT,
    READ_RANGE_GUARD_SCRIPT_NAME, hook_entries,
};

use super::{WorkerKind, WorkerSetupInput};

/// Directory-name prefix for the content-addressed ranged-read gate
/// (`read-range-guard-<sha256>/boss-read-range-guard.py`).
pub(crate) const READ_RANGE_GUARD_KIND: &str = "read-range-guard";

/// Directory-name prefix for the content-addressed CI-watch gate
/// (`ci-watch-guard-<sha256>/boss-ci-watch-guard.py`).
pub(crate) const CI_WATCH_GUARD_KIND: &str = "ci-watch-guard";

/// Absolute path to this engine build's ranged-read gate under
/// [`super::worker_settings_dir`].
pub fn read_range_guard_script_path() -> PathBuf {
    read_range_guard_script_path_in(&super::worker_settings_dir())
}

fn read_range_guard_script_path_in(dir: &Path) -> PathBuf {
    super::content_addressed_guard_path(
        dir,
        READ_RANGE_GUARD_KIND,
        READ_RANGE_GUARD_SCRIPT_NAME,
        READ_RANGE_GUARD_SCRIPT.as_bytes(),
    )
}

/// Write the ranged-read gate into a content-addressed directory under `dir`.
/// Same write-once contract as [`super::ensure_path_guard_script_in`].
pub fn ensure_read_range_guard_script_in(dir: &Path) -> io::Result<PathBuf> {
    super::ensure_content_addressed_script(
        dir,
        READ_RANGE_GUARD_KIND,
        READ_RANGE_GUARD_SCRIPT_NAME,
        READ_RANGE_GUARD_SCRIPT.as_bytes(),
    )
}

/// Absolute path to this engine build's CI-watch gate under
/// [`super::worker_settings_dir`].
pub fn ci_watch_guard_script_path() -> PathBuf {
    ci_watch_guard_script_path_in(&super::worker_settings_dir())
}

fn ci_watch_guard_script_path_in(dir: &Path) -> PathBuf {
    super::content_addressed_guard_path(
        dir,
        CI_WATCH_GUARD_KIND,
        CI_WATCH_GUARD_SCRIPT_NAME,
        CI_WATCH_GUARD_SCRIPT.as_bytes(),
    )
}

/// Write the CI-watch gate into a content-addressed directory under `dir`.
/// Same write-once contract as [`super::ensure_path_guard_script_in`].
pub fn ensure_ci_watch_guard_script_in(dir: &Path) -> io::Result<PathBuf> {
    super::ensure_content_addressed_script(
        dir,
        CI_WATCH_GUARD_KIND,
        CI_WATCH_GUARD_SCRIPT_NAME,
        CI_WATCH_GUARD_SCRIPT.as_bytes(),
    )
}

fn is_armed(input: &WorkerSetupInput, options: &LaunchOptions) -> bool {
    input.worker_kind == WorkerKind::Standard && (options.ranged_reads || options.ci_watch_guard)
}

/// Materialise the scripts `options` arms for `input`'s worker into `dir`.
/// A no-op for a worker that is not armed.
pub(super) fn ensure_scripts_in(dir: &Path, input: &WorkerSetupInput, options: &LaunchOptions) -> io::Result<()> {
    if !is_armed(input, options) {
        return Ok(());
    }
    if options.ranged_reads {
        ensure_read_range_guard_script_in(dir)?;
    }
    if options.ci_watch_guard {
        ensure_ci_watch_guard_script_in(dir)?;
    }
    Ok(())
}

/// Append the armed guards' hook entries to the `PreToolUse` array of a
/// rendered settings value. Nothing is added when the worker is not armed, or
/// when the value has no `PreToolUse` array (a driver whose hooks do not live
/// in the settings file).
pub(super) fn layer_hooks(value: &mut serde_json::Value, input: &WorkerSetupInput, options: &LaunchOptions) {
    if !is_armed(input, options) {
        return;
    }
    let scripts = ExperimentGuardScripts {
        read_range: options.ranged_reads.then(read_range_guard_script_path),
        ci_watch: options.ci_watch_guard.then(ci_watch_guard_script_path),
    };
    if let Some(pre_tool_use) = value["hooks"]["PreToolUse"].as_array_mut() {
        pre_tool_use.extend(hook_entries(true, &scripts));
    }
}

/// Restore this build's copy of each experiment guard that a settings file in
/// `dir` still points at (TMPDIR churn may have removed it). A guard no
/// settings file references is not written: an engine with the experiments
/// off leaves nothing on disk.
pub(super) fn heal_referenced_scripts_in(dir: &Path) {
    let referenced = super::referenced_guard_dir_names(dir);
    let is_referenced = |script: PathBuf| {
        script
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|name| referenced.iter().any(|r| r == name))
    };
    if is_referenced(read_range_guard_script_path_in(dir))
        && let Err(err) = ensure_read_range_guard_script_in(dir)
    {
        tracing::warn!(dir = %dir.display(), ?err, "failed to refresh read-range guard script during settings heal");
    }
    if is_referenced(ci_watch_guard_script_path_in(dir))
        && let Err(err) = ensure_ci_watch_guard_script_in(dir)
    {
        tracing::warn!(dir = %dir.display(), ?err, "failed to refresh ci-watch guard script during settings heal");
    }
}
