//! The pre-push `checkleft` gate: locate the binary, run it, and refuse the
//! push when it reports findings.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::errors::{CubeError, Result};
use crate::app::stage::run_stage;
use crate::command_runner::{CommandInvocation, RealCommandRunner};

/// Environment variable set by the Boss engine on a treated worker run to
/// opt that run's push path out of the pre-push checkleft gate (the
/// `ci_as_checkleft` experiment, where CI's checkleft step replaces the local
/// pre-push gate). Kept in lockstep with
/// `boss_driver::CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_ENV`.
pub(super) const SKIP_CHECKLEFT_GATE_ENV: &str = "CUBE_SKIP_PREPUSH_CHECKLEFT_GATE";

/// The sole exact value of [`SKIP_CHECKLEFT_GATE_ENV`] that skips the pre-push
/// checkleft gate. Any other value — absent, empty, malformed, or non-UTF-8 —
/// fails closed and enforces the gate. Kept in lockstep with
/// `boss_driver::CUBE_SKIP_PREPUSH_CHECKLEFT_GATE_VALUE`.
pub(super) const SKIP_CHECKLEFT_GATE_VALUE: &str = "ci_as_checkleft";

/// Whether an explicit treatment mode in [`SKIP_CHECKLEFT_GATE_ENV`] skips
/// the pre-push checkleft gate. Fail-closed: only the exact token
/// [`SKIP_CHECKLEFT_GATE_VALUE`] returns `true`.
pub(super) fn should_skip_checkleft_gate_from_env(value: Option<&OsStr>) -> bool {
    value.and_then(OsStr::to_str) == Some(SKIP_CHECKLEFT_GATE_VALUE)
}

/// Upper bound on the `repobin exec checkleft --version` probe, which pays a
/// cold dispatch-cache miss (a full `bazel build //tools/checkleft:checkleft`)
/// on the first call after a source change. On a host already running several
/// Bazel compiles that build can take tens of minutes; a short kill cancels
/// the client and throws away the compile. Two hours is the floor. A timeout
/// here is treated the same as a failed probe: resolution only falls back to
/// `<cwd>/bin/checkleft` or a standalone (non-repobin) `checkleft` on PATH,
/// and otherwise keeps the authoritative repobin so the gate fails loudly.
const CHECKLEFT_PROBE_TIMEOUT: Duration = Duration::from_secs(7200);

/// Upper bound on the real `checkleft run` invocation. `checkleft` drives
/// Bazel, and a still-compiling build is progress even when other builds
/// share the machine. Two hours is the floor so the gate does not fail-open
/// an unchecked push. A timeout is not a reason to rerun the same command
/// under the same cap.
const CHECKLEFT_RUN_TIMEOUT: Duration = Duration::from_secs(7200);

/// Run the repository's checkleft against the outgoing changes before a
/// push, refusing the push when checkleft reports errors.
///
/// This is the ergonomic, sanctioned-flow half of the "run checkleft
/// before every PR push" guard — the same enforcement the Boss runtime
/// applies to raw `jj git push` is applied here for `cube pr create` /
/// `cube pr update`, and it also runs for a rung-0
/// conflict-ladder push (`CubeClient::push_resolution` calls straight into
/// `cube --json workspace push`, with no Claude Code session and therefore
/// no `PreToolUse` hook involved). That path additionally builds Bazel
/// repositories before publishing, independently of checkleft lint policy.
/// Single source of truth: it shells out to
/// checkleft and trusts its exit code (0 = clean, non-zero = errors) — no
/// policy logic is duplicated. checkleft's own "no CHECKS.yaml → exit 0"
/// behaviour means repos without convention checks pass transparently.
///
/// Bypass is checkleft's own `BYPASS_<CHECK>=<reason>` directives in the
/// commit message / PR description; there is no separate cube-level
/// override.
///
/// Fail-open by construction: when no checkleft binary is found the gate
/// is a no-op, but a clear warning is emitted to stderr so the skip is
/// visible rather than silent. The only refusal is a checkleft that
/// actually reported errors. Resolution order: see [`resolve_checkleft_bin`].
///
/// `pr_description` is the PR body text this push is about to submit, when
/// known (e.g. `cube pr create --body`/`--body-file`). It is exported to the
/// checkleft subprocess as `CHECKS_PR_DESCRIPTION`, which checkleft honours
/// at its highest precedence (see `resolve_pr_description` in
/// `tools/checkleft/src/main.rs`) — without it, `changeset`-scope checks
/// that read the PR description have nothing to scan at `pr create` time,
/// because the PR does not exist yet and no CI env vars are set locally.
/// Pass `None` when there is no PR body to check (e.g. `cube pr update` /
/// `cube pr push`, where the PR already exists and checkleft's own
/// branch→PR lookup resolves the real description).
pub(super) fn run_checkleft_gate(cwd: &Path, pr_description: Option<&str>) -> Result<()> {
    run_checkleft_gate_with_mode(
        cwd,
        std::env::var_os(SKIP_CHECKLEFT_GATE_ENV).as_deref(),
        pr_description,
        resolve_checkleft_bin,
    )
}

/// Gate entry point with an explicit treatment-mode value and binary resolver.
/// Separated from [`run_checkleft_gate`] so tests can verify fail-closed mode
/// parsing without mutating process env and confirm that skipping avoids even
/// probing/building `checkleft`.
pub(super) fn run_checkleft_gate_with_mode<F>(
    cwd: &Path,
    skip_mode: Option<&OsStr>,
    pr_description: Option<&str>,
    resolve_bin: F,
) -> Result<()>
where
    F: FnOnce(&Path) -> Option<Vec<PathBuf>>,
{
    if should_skip_checkleft_gate_from_env(skip_mode) {
        eprintln!(
            "cube: pre-push checkleft gate skipped ({SKIP_CHECKLEFT_GATE_ENV}={SKIP_CHECKLEFT_GATE_VALUE}; \
             CI enforces checkleft for this run)"
        );
        return Ok(());
    }
    run_stage("running checkleft push-gate", || {
        run_checkleft_gate_impl(cwd, resolve_bin(cwd), pr_description)
    })
}

/// Inner implementation: runs `checkleft run` using the given argv prefix
/// (program plus any leading args, e.g. `[repobin, "exec", "checkleft"]`),
/// or emits a skip warning and returns `Ok(())` when `checkleft` is `None`.
/// Separated from [`run_checkleft_gate`] so tests can inject a pre-resolved
/// command without modifying global PATH.
pub(super) fn run_checkleft_gate_impl(
    cwd: &Path,
    checkleft: Option<Vec<PathBuf>>,
    pr_description: Option<&str>,
) -> Result<()> {
    let Some(checkleft) = checkleft else {
        eprintln!(
            "cube: checkleft not found via CUBE_CHECKLEFT_BIN, repobin, {}/bin/checkleft, or PATH \
             — push gate SKIPPED",
            cwd.display()
        );
        return Ok(());
    };
    let Some((program, leading_args)) = checkleft.split_first() else {
        eprintln!("cube: checkleft resolution produced an empty command — push gate SKIPPED");
        return Ok(());
    };

    let mut args: Vec<String> = leading_args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    args.push("run".to_string());
    // Explicitly clear CHECKS_PR_DESCRIPTION rather than merely not-setting it
    // when `pr_description` is `None`: an inherited CHECKS_PR_DESCRIPTION in
    // cube's environment would silently override checkleft's own branch->PR
    // lookup. Also clear Bazel's `bazel run` directory variables because
    // checkleft honours BUILD_WORKING_DIRECTORY over cwd, so an inherited
    // variable (for example from a `bazel run`-launched Boss engine or
    // wrapper) would silently run checkleft against a different checkout
    // instead of `cwd`.
    let env = pr_description
        .map(|pr_description| vec![("CHECKS_PR_DESCRIPTION".to_string(), pr_description.to_string())])
        .unwrap_or_default();
    let env_remove: &[&str] = if pr_description.is_some() {
        &["BUILD_WORKING_DIRECTORY", "BUILD_WORKSPACE_DIRECTORY"]
    } else {
        &[
            "CHECKS_PR_DESCRIPTION",
            "BUILD_WORKING_DIRECTORY",
            "BUILD_WORKSPACE_DIRECTORY",
        ]
    };
    let invocation = CommandInvocation {
        cwd: cwd.to_path_buf(),
        program: program.to_string_lossy().into_owned(),
        args,
        env,
    };
    let output =
        match RealCommandRunner.run_with_timeout_capturing_output(&invocation, env_remove, CHECKLEFT_RUN_TIMEOUT) {
            Ok(Some(output)) => output,
            // Ran past its budget (a wedged bazel build) — fail open rather than
            // block a push on an infrastructure problem unrelated to the change.
            Ok(None) => {
                eprintln!(
                    "cube: checkleft run did not finish within {}s — push gate SKIPPED",
                    CHECKLEFT_RUN_TIMEOUT.as_secs()
                );
                return Ok(());
            }
            // Could not execute checkleft at all (missing/non-executable binary,
            // permission denied) — the process never started, so report that
            // distinctly rather than implying it ran and timed out.
            Err(e) => {
                eprintln!(
                    "cube: could not execute checkleft ({}): {e} — push gate SKIPPED",
                    program.display()
                );
                return Ok(());
            }
        };
    if output.status.success() {
        return Ok(());
    }

    // checkleft prints its findings to stdout; the CommandFailed path of
    // the shared runner only keeps stderr, so we run checkleft directly to
    // surface the findings in the refusal.
    let findings = String::from_utf8_lossy(&output.stdout);
    let findings = findings.trim();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stderr = stderr.trim();
    // Empty stdout with non-empty stderr means checkleft exited nonzero before
    // producing any findings — this is an internal/operational error (e.g. a
    // VCS detection failure), not a policy violation. Use a clearly distinct
    // message so users don't try to fix policy or reach for BYPASS unnecessarily.
    if findings.is_empty() {
        return Err(CubeError::InvalidArgument(format!(
            "Push blocked: checkleft internal error — this is a bug, not a policy \
             violation. Please report it.\n\n{stderr}"
        )));
    }
    Err(CubeError::InvalidArgument(format!(
        "checkleft found errors that must be fixed before pushing to GitHub:\n\n{findings}\n\n\
         Fix the findings above and retry. If a finding is a genuine false positive, add a \
         `BYPASS_<CHECK_NAME>=<reason>` line to your commit message or the PR description \
         (the PR description wins), then retry."
    )))
}

/// Resolve the checkleft binary to run for the push gate. Returns the argv
/// prefix (program plus any leading args) that runs checkleft's `run`
/// subcommand, or `None` when no checkleft is available (the gate then
/// no-ops with a warning).
///
/// Resolution order matches the Claude Code `PreToolUse` push-guard script
/// (`resolve_checkleft_command` in
/// `tools/boss/engine/driver/src/checkleft_push_guard.py`) — the other
/// checkleft push gate in the repo, which runs for interactive worker
/// pushes rather than the rung-0/`cube pr` pushes this gate covers:
///   1. `CUBE_CHECKLEFT_BIN` env override (explicit path, used as-is)
///   2. `repobin exec checkleft` via a `repobin` found at
///      `$BOSS_BIN_DIR/repobin`, then `<cwd>/bin/repobin`, then on `PATH`
///      (the push guard does not search PATH for `repobin`; cube still
///      does as a last resort because it is also invoked outside Boss),
///      probed via [`probe_repobin_checkleft`] (see
///      [`resolve_checkleft_bin_with_boss_dir`] for `Ready` / `NotConfigured` /
///      `Failed` handling) — a bare `checkleft` on `PATH` can silently resolve
///      to an unrelated, stale build (e.g. an old `cargo install checkleft` or
///      a stale `~/bin/repobin` copy)
///   3. `<cwd>/bin/checkleft` (repobin-installed artifact or shim)
///   4. `checkleft` on PATH (standalone binary, or PATH-based repobin only
///      when step 2 did not already resolve an authoritative repobin)
pub(super) fn resolve_checkleft_bin(cwd: &Path) -> Option<Vec<PathBuf>> {
    let boss_bin_dir = std::env::var_os("BOSS_BIN_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    resolve_checkleft_bin_with_boss_dir(
        cwd,
        std::env::var_os("CUBE_CHECKLEFT_BIN"),
        boss_bin_dir.as_deref(),
        std::env::var_os("PATH"),
    )
}

/// Core checkleft command resolver with injectable env inputs for testing.
///
/// After probing an authoritative `repobin` (`$BOSS_BIN_DIR/repobin`,
/// `<cwd>/bin/repobin`, or PATH `repobin`), the three probe outcomes are
/// handled as follows:
/// - [`RepobinProbe::Ready`] (exit 0): immediately return `[repobin, "exec", "checkleft"]`.
/// - [`RepobinProbe::NotConfigured`] (exit 3: `ConfigNotFound` / `ToolNotConfigured` /
///   `ToolNotConfiguredAnywhere`): fall through to `<cwd>/bin/checkleft` and then
///   to a standalone (non-repobin) `checkleft` on `PATH`; if `PATH` only has a
///   repobin multiplexer, return `None` rather than invoking a stale peer.
/// - [`RepobinProbe::Failed`] (any other non-zero exit, timeout, or exec error):
///   still allow `<cwd>/bin/checkleft` or a standalone (non-repobin) `checkleft`
///   on `PATH`, but when the `PATH` candidate is a repobin multiplexer or no
///   fallback exists, keep `[repobin, "exec", "checkleft"]` so `run` blocks
///   loudly with the underlying build/materialization error instead of silently
///   running a stale peer or failing open.
pub(super) fn resolve_checkleft_bin_with_boss_dir(
    cwd: &Path,
    override_path: Option<std::ffi::OsString>,
    boss_bin_dir: Option<&Path>,
    search_path: Option<std::ffi::OsString>,
) -> Option<Vec<PathBuf>> {
    if let Some(override_path) = override_path {
        let path = PathBuf::from(override_path);
        return path.is_file().then_some(vec![path]);
    }
    let resolved_repobin = resolve_repobin(cwd, boss_bin_dir, search_path.as_ref());
    let probe = resolved_repobin
        .as_deref()
        .map(|repobin| probe_repobin_checkleft(repobin, cwd));
    if let (Some(repobin), Some(RepobinProbe::Ready)) = (&resolved_repobin, probe) {
        return Some(vec![repobin.clone(), PathBuf::from("exec"), PathBuf::from("checkleft")]);
    }
    let candidate = cwd.join("bin").join("checkleft");
    if candidate.is_file() {
        return Some(vec![candidate]);
    }
    if let Ok(path_checkleft) = which::which_in("checkleft", search_path, cwd) {
        // When an authoritative repobin (e.g. `$BOSS_BIN_DIR/repobin`) was
        // already probed above, never fall back to a stale `~/bin/checkleft ->
        // repobin` multiplexer on PATH: if the probe failed with a build or
        // materialization error, run the authoritative repobin so `run` blocks
        // loudly with that error instead of executing an outdated `~/bin/repobin`.
        if resolved_repobin.is_some() && is_repobin_multiplexer(&path_checkleft) {
            return match (resolved_repobin, probe) {
                (Some(repobin), Some(RepobinProbe::Failed)) => {
                    Some(vec![repobin, PathBuf::from("exec"), PathBuf::from("checkleft")])
                }
                _ => None,
            };
        }
        return Some(vec![path_checkleft]);
    }
    if let (Some(repobin), Some(RepobinProbe::Failed)) = (resolved_repobin, probe) {
        return Some(vec![repobin, PathBuf::from("exec"), PathBuf::from("checkleft")]);
    }
    None
}

/// Resolve the `repobin` binary: `$BOSS_BIN_DIR/repobin` (the copy shipped
/// with Boss.app) first, then `<cwd>/bin/repobin`, then a PATH search.
/// Matches `resolve_repobin` in `checkleft_push_guard.py` for the first two
/// steps; PATH is cube-only so a non-Boss `cube pr` still finds an installed
/// `repobin`.
fn resolve_repobin(
    cwd: &Path,
    boss_bin_dir: Option<&Path>,
    search_path: Option<&std::ffi::OsString>,
) -> Option<PathBuf> {
    if let Some(bundle_dir) = boss_bin_dir {
        let bundled = bundle_dir.join("repobin");
        if bundled.is_file() {
            return Some(bundled);
        }
    }
    let candidate = cwd.join("bin").join("repobin");
    if candidate.is_file() {
        return Some(candidate);
    }
    which::which_in("repobin", search_path, cwd).ok()
}

/// Whether `path` is a `repobin` multiplexer (basename `repobin` or
/// `repobin-shim.sh`, including a symlink whose target has that name).
///
/// Body-identical to `is_build_from_source_shim` in
/// `tools/boss/engine/worker-bin/src/lib.rs`. Cube cannot depend on that
/// engine crate (it is a standalone CLI with a tighter dependency set), so
/// keep the two predicates in lockstep when the shim names change.
fn is_repobin_multiplexer(path: &Path) -> bool {
    if path
        .file_name()
        .is_some_and(|name| name == "repobin" || name == "repobin-shim.sh")
    {
        return true;
    }
    std::fs::canonicalize(path)
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|name| name == "repobin" || name == "repobin-shim.sh")
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepobinProbe {
    /// `repobin exec checkleft --version` succeeded.
    Ready,
    /// `repobin` exited [`REPOBIN_NOT_CONFIGURED_EXIT`] (`ConfigNotFound` /
    /// `ToolNotConfigured` / `ToolNotConfiguredAnywhere`): checkleft is not
    /// configured via repobin for this repository.
    NotConfigured,
    /// `repobin` failed to build, materialize, or execute a configured checkleft.
    Failed,
}

/// Keep in lockstep with `repobin::app::EXIT_NOT_CONFIGURED`. Parse / pin /
/// lock errors use exit 2 and must be treated as [`RepobinProbe::Failed`].
const REPOBIN_NOT_CONFIGURED_EXIT: i32 = 3;

/// Confirm `repobin exec checkleft` can actually dispatch before the gate
/// trusts it for the real `run` invocation.
fn probe_repobin_checkleft(repobin: &Path, cwd: &Path) -> RepobinProbe {
    let invocation = CommandInvocation {
        cwd: cwd.to_path_buf(),
        program: repobin.to_string_lossy().into_owned(),
        args: vec!["exec".to_string(), "checkleft".to_string(), "--version".to_string()],
        env: vec![],
    };
    match RealCommandRunner.run_with_timeout_capturing_output(&invocation, &[], CHECKLEFT_PROBE_TIMEOUT) {
        Ok(Some(output)) if output.status.success() => RepobinProbe::Ready,
        Ok(Some(output)) if output.status.code() == Some(REPOBIN_NOT_CONFIGURED_EXIT) => RepobinProbe::NotConfigured,
        Ok(Some(_)) | Ok(None) | Err(_) => RepobinProbe::Failed,
    }
}

#[cfg(test)]
mod timeout_floor_tests {
    use super::*;

    #[test]
    fn checkleft_timeouts_keep_a_two_hour_floor() {
        let floor = Duration::from_secs(7200);
        assert!(CHECKLEFT_PROBE_TIMEOUT >= floor);
        assert!(CHECKLEFT_RUN_TIMEOUT >= floor);
    }
}
