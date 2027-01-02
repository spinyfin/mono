//! Fail-closed PreToolUse guard materialisation.
//!
//! Codex treats a crashed, timed-out, or unlaunchable hook as approval.
//! By default, [`materialize_fail_closed_guard`] runs the guard through the
//! single-process chain runner ([`super::guard_runner`]) so those cases become
//! a block and a trace record is written. The per-guard shim+wrapper helpers
//! ([`prepare_fail_closed_home`], [`wrap_existing_guard`]) remain as the
//! fallback when `codex_single_process_guard_chain` is disabled.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use boss_engine_codex_hook_trust::sha256_hex_prefixed;

use super::guard_runner::{self, ChainGuard};
use super::guard_trace::{GUARD_TRACE_SHIM_FILENAME, GUARD_TRACE_SHIM_SCRIPT, guard_trace_path, wrapper_body};
use super::{MaterializedGuard, write_executable};

/// Materialise one PreToolUse guard through the single-process fail-closed
/// guard chain runner used by workers (and the Codex coordinator).
///
/// Writes `00_{name}.py`, `boss_guard_chain.json`, and `boss_guard_chain.sh`
/// under `$CODEX_HOME/guards/`. The returned `command_path` is the wrapper,
/// which is what Codex must invoke.
pub fn materialize_fail_closed_guard(
    codex_home: &Path,
    name: &'static str,
    script: &str,
    matcher: &'static str,
    use_chain: bool,
) -> anyhow::Result<MaterializedGuard> {
    let guards_dir = codex_home.join("guards");
    fs::create_dir_all(&guards_dir).with_context(|| format!("creating {}", guards_dir.display()))?;
    let guard_name = format!("00_{name}");
    let guard_path = guards_dir.join(format!("{guard_name}.py"));
    write_executable(&guard_path, script)?;
    if !use_chain {
        let ctx = prepare_fail_closed_home(codex_home)?;
        return wrap_existing_guard(&ctx, &guard_name, &guard_path, matcher, &[], None);
    }
    let trace_path = guard_trace_path(codex_home);
    let mut guard = guard_runner::materialize_guard_chain(
        &guards_dir,
        &trace_path,
        &[ChainGuard {
            name: guard_name,
            path: guard_path,
            matcher,
            extra_env: Vec::new(),
        }],
        None,
    )?;
    guard.matcher = Some(matcher);
    Ok(guard)
}

pub(super) struct FailClosedHome {
    pub guards_dir: PathBuf,
    shim: PathBuf,
    shim_sha256: String,
    trace_path: PathBuf,
}

pub(super) fn prepare_fail_closed_home(codex_home: &Path) -> anyhow::Result<FailClosedHome> {
    let guards_dir = codex_home.join("guards");
    fs::create_dir_all(&guards_dir).with_context(|| format!("creating {}", guards_dir.display()))?;
    let shim = guards_dir.join(GUARD_TRACE_SHIM_FILENAME);
    write_executable(&shim, GUARD_TRACE_SHIM_SCRIPT)?;
    let shim_sha256 = sha256_hex_prefixed(GUARD_TRACE_SHIM_SCRIPT.as_bytes());
    let trace_path = guard_trace_path(codex_home);
    Ok(FailClosedHome {
        guards_dir,
        shim,
        shim_sha256,
        trace_path,
    })
}

pub(super) fn wrap_existing_guard(
    ctx: &FailClosedHome,
    guard_name: &str,
    guard_path: &Path,
    matcher: &'static str,
    extra_env: &[(&str, String)],
    timeout_sec: Option<u64>,
) -> anyhow::Result<MaterializedGuard> {
    // Content-bind the guard the shim will run. The trust gate hashes the
    // wrapper (the `command` path); this is what keeps the guard itself
    // bound, and the shim re-checks it on every invocation.
    let guard_sha256 =
        sha256_hex_prefixed(&fs::read(guard_path).with_context(|| format!("reading guard {}", guard_path.display()))?);
    let wrapper = ctx.guards_dir.join(format!("{guard_name}.sh"));
    write_executable(
        &wrapper,
        &wrapper_body(
            &ctx.shim,
            &ctx.shim_sha256,
            guard_path,
            guard_name,
            &guard_sha256,
            &ctx.trace_path,
            extra_env,
        ),
    )?;
    Ok(MaterializedGuard {
        command_path: fs::canonicalize(&wrapper).unwrap_or(wrapper),
        matcher: Some(matcher),
        timeout_sec,
    })
}
