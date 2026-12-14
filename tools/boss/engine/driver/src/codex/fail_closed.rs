//! Fail-closed PreToolUse guard materialisation (shim + wrapper).
//!
//! Codex treats a crashed, timed-out, or unlaunchable hook as approval. Every
//! Boss-owned Codex guard therefore runs through [`wrapper_body`] so those
//! cases become a block, the shim sha256 is verified on each call, and a
//! trace is recorded.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Context;
use boss_engine_codex_hook_trust::sha256_hex_prefixed;

use super::guard_trace::{GUARD_TRACE_SHIM_FILENAME, GUARD_TRACE_SHIM_SCRIPT, guard_trace_path, wrapper_body};
use super::{MaterializedGuard, write_executable};

/// Materialise one PreToolUse guard through the fail-closed shim+wrapper
/// chain workers use.
///
/// Writes `$CODEX_HOME/guards/boss_guard_trace.py`, `00_{name}.py`, and
/// `00_{name}.sh`. The returned `command_path` is the wrapper, which is
/// what Codex must invoke.
pub fn materialize_fail_closed_guard(
    codex_home: &Path,
    name: &'static str,
    script: &str,
    matcher: &'static str,
) -> anyhow::Result<MaterializedGuard> {
    let ctx = prepare_fail_closed_home(codex_home)?;
    wrap_inline_guard(&ctx, 0, name, script, matcher, &[], None)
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

fn wrap_inline_guard(
    ctx: &FailClosedHome,
    index: usize,
    name: &str,
    script: &str,
    matcher: &'static str,
    extra_env: &[(&str, String)],
    timeout_sec: Option<u64>,
) -> anyhow::Result<MaterializedGuard> {
    let guard_name = format!("{index:02}_{name}");
    let guard_path = ctx.guards_dir.join(format!("{guard_name}.py"));
    write_executable(&guard_path, script)?;
    wrap_existing_guard(ctx, &guard_name, &guard_path, matcher, extra_env, timeout_sec)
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
