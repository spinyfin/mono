//! Deterministic resolution of engine-owned binaries a worker will actually run.
//!
//! # The problem this exists to solve
//!
//! Workers are told (by the engine-authored `CLAUDE.md` / `AGENTS.md`) to
//! run `boss pr status` before deciding between `cube pr create` and
//! `cube pr update`. That instruction is only worth anything if the bare
//! word `boss` resolves to the CLI that ships with the running engine.
//!
//! It did not. The engine's guarantee was *positional*: `spawn_flow`
//! hands the pane a sanitized `PATH`, and the pane's first shell line
//! re-prepends `$BOSS_BIN_DIR` after the login shell's rc files have
//! rebuilt `PATH`. Both of those are one-shot prepends of a directory,
//! and both are no-ops when `BOSS_BIN_DIR` is unset — which is exactly
//! the case for an engine started from a checkout (`bazel run
//! //tools/boss/engine/core:engine`). In that mode no `boss` exists on
//! the worker's `PATH` at all except whatever the user's dotfiles put
//! there, and on a developer machine that is typically a
//! [repobin](../../../repobin) multiplexer symlink in `~/bin` which
//! *builds the CLI from source with Bazel on first use*.
//!
//! When that build fails the worker pays ~30 seconds, gets a wall of
//! Bazel output, and — as observed in the field — quietly drops the
//! `boss pr status` step and carries on making its create-vs-update
//! decision blind.
//!
//! # The fix
//!
//! The engine already *has* an already-built `boss`: bundled next to
//! itself in installed mode, and in its own runfiles in dev mode. This
//! crate resolves that binary by absolute path — deliberately **without
//! ever searching `PATH`**, since a `PATH` search is precisely how the
//! repobin shim wins — and materializes a tiny per-workspace launcher
//! directory containing pinned `boss` and `cube` launchers, plus a repository
//! `checkleft` launcher when the workspace's `REPOBIN.toml` declares that
//! tool (see [`environment`]), and refusing launchers for bare Rust tools when
//! the workspace uses a Bazel Rust toolchain (see [`rust_tools`]).
//!
//! Two properties are load-bearing:
//!
//! * **The launcher dir holds only worker-safe launchers.** Unlike
//!   prepending `$BOSS_BIN_DIR` (a bundle directory that also contains
//!   `bossctl`, `cube` and the engine), a dedicated dir cannot leak
//!   Boss-tier tooling into a worker session. `bossctl` is Boss-tier and
//!   stays off the worker's `PATH`. The `cube` launcher likewise pins the
//!   engine-owned binary; workers compose their own PR descriptions.
//! * **An unresolvable `boss` fails loudly and instantly.** When
//!   resolution comes up empty the launcher is still written, but it
//!   prints a specific diagnostic and exits 127 immediately. It never
//!   falls through to a build-from-source shim and never exits 0. A
//!   silent no-op is the worst outcome; a fast, named failure is the
//!   whole point.
//!
//! Nothing here swallows a failure or substitutes a stale prebuilt: the
//! only binary the launcher will ever `exec` is the one shipped with the
//! engine that spawned the worker, which is the coherent build by
//! construction.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub mod agent_bazelrc;
pub mod environment;
mod opencode;
pub mod rust_tools;

pub use opencode::{BOSS_OPENCODE_BIN_ENV, resolve_opencode, resolve_opencode_from_process};

/// Basename of the launcher the engine writes for workers.
const BOSS_LAUNCHER_NAME: &str = "boss";

/// Basename of the launcher that pins `cube` to the engine-owned binary.
const CUBE_LAUNCHER_NAME: &str = "cube";

/// Basename of the coordinator's durable agent host.
const BOSS_AGENT_HOST_BASENAME: &str = "boss-agent-host";

/// Basename of the bundled Claude ACP adapter the native coordinator chat spawns.
const CLAUDE_AGENT_ACP_BASENAME: &str = "claude-agent-acp";

/// Basename of the bundled Codex ACP adapter the optional coordinator driver spawns.
const CODEX_AGENT_ACP_BASENAME: &str = "codex-agent-acp";

/// Basename of the coordinator Codex CLI shipped next to the adapter.
/// Distinct from worker `codex` (a different pin).
const CODEX_CLI_BASENAME: &str = "codex-cli";

/// Basename of the repobin multiplexer. A candidate that resolves to
/// this is a build-from-source shim, not a built binary — see
/// [`is_build_from_source_shim`].
const REPOBIN_NAME: &str = "repobin";

/// Basename of the optional `checkleft` launcher. Written only when the
/// workspace's `REPOBIN.toml` declares `checkleft`
/// ([`environment::sync_checkleft_launcher`]); it dispatches through the
/// engine-owned repobin and never falls back to a PATH copy.
const CHECKLEFT_LAUNCHER_NAME: &str = "checkleft";

/// Workspace-relative path of the `boss` CLI under runfiles / bazel-bin.
const BOSS_CLI_RUNFILES_REL: &str = "tools/boss/cli/boss";

/// Workspace-relative path of the `boss-event` shim under runfiles / bazel-bin.
const BOSS_EVENT_RUNFILES_REL: &str = "tools/boss/event-shim/boss-event";

/// Workspace-relative path of the `boss-agent-host` binary under runfiles / bazel-bin.
const BOSS_AGENT_HOST_RUNFILES_REL: &str = "tools/boss/agent-host/boss-agent-host";

/// Workspace-relative path of the bundled `claude-agent-acp` adapter under runfiles / bazel-bin.
const CLAUDE_AGENT_ACP_RUNFILES_REL: &str = "tools/boss/claude-agent-acp/claude-agent-acp";

/// Workspace-relative path of the bundled `codex-agent-acp` adapter under runfiles / bazel-bin.
const CODEX_AGENT_ACP_RUNFILES_REL: &str = "tools/boss/codex-agent-acp/codex-agent-acp";

/// Workspace-relative path of the bundled coordinator `codex-cli` under runfiles / bazel-bin.
const CODEX_CLI_RUNFILES_REL: &str = "tools/boss/codex-agent-acp/codex-cli";

/// Directory name, relative to the worker settings dir, that holds the
/// generated launcher(s). Each workspace gets its own subdirectory under
/// this (keyed by workspace name, same scheme as worker settings files).
pub const WORKER_BIN_SUBDIR: &str = "bin";

/// Name of the env var carrying the launcher dir to the worker. The
/// pane's first shell line prepends it to `PATH` *after* the
/// `$BOSS_BIN_DIR` prepend, so the launcher wins over the bundle.
pub const WORKER_BIN_DIR_ENV: &str = "BOSS_WORKER_BIN_DIR";

/// Env var carrying the absolute path of this workspace's `boss` launcher.
/// Workers are taught to invoke [`WORKER_BOSS_INVOCATION`] rather than the
/// bare word `boss`: a driver shell snapshot can demote the launcher
/// directory on `PATH`, and a PATH entry is not a binary.
pub const BOSS_BIN_ENV: &str = "BOSS_BIN";

/// Env var carrying the absolute path of this workspace's `cube` launcher.
/// Same contract as [`BOSS_BIN_ENV`]: name the binary, not a PATH entry.
pub const CUBE_BIN_ENV: &str = "CUBE_BIN";

/// Env var carrying the absolute path of this workspace's `checkleft`
/// launcher. Same contract as [`BOSS_BIN_ENV`]: name the binary, not a PATH
/// entry that a driver shell may reorder.
pub const CHECKLEFT_BIN_ENV: &str = "CHECKLEFT_BIN";

/// Env var set to `1` when this workspace uses a Bazel Rust toolchain, so
/// the launch guard refuses bare rustfmt/rustc/cargo/rustup the same way
/// the refusing launchers do. Unset in Cargo-only repositories so host
/// cargo remains usable. Mirrors [`CHECKLEFT_BIN_ENV`] gating
/// `WATCH_CHECKLEFT`.
pub const REFUSE_BARE_RUST_ENV: &str = "BOSS_REFUSE_BARE_RUST";

/// Shell token workers are taught to run instead of a PATH-resolved `boss`.
pub const WORKER_BOSS_INVOCATION: &str = r#""$BOSS_BIN""#;

/// Shell token workers are taught to run instead of a PATH-resolved `cube`.
pub const WORKER_CUBE_INVOCATION: &str = r#""$CUBE_BIN""#;

/// Env var that overrides `boss` CLI resolution outright. Tests and
/// operators use it; it is honoured before every filesystem candidate.
pub const BOSS_CLI_BIN_ENV: &str = "BOSS_CLI_BIN";

/// Env var that overrides `cube` CLI resolution outright. Same contract
/// as [`BOSS_CLI_BIN_ENV`].
pub const CUBE_CLI_BIN_ENV: &str = "CUBE_CLI_BIN";

/// Env var that overrides `boss-agent-host` resolution outright. Same
/// contract as [`BOSS_CLI_BIN_ENV`].
pub const BOSS_AGENT_HOST_BIN_ENV: &str = "BOSS_AGENT_HOST_BIN";

/// Env var naming the installed bundle's bin directory
/// (`Boss.app/Contents/Resources/bin`). Set by the macOS app.
pub const BOSS_BIN_DIR_ENV: &str = "BOSS_BIN_DIR";

/// Env var set by `bazel run` to the checkout it was launched from.
pub const BUILD_WORKSPACE_DIRECTORY_ENV: &str = "BUILD_WORKSPACE_DIRECTORY";

/// Workspace-relative path of the `cube` CLI under runfiles / bazel-bin.
const CUBE_CLI_RUNFILES_REL: &str = "tools/cube/cube";

/// Every executable name the engine may write into the launcher directory.
/// `boss` and `cube` are always thin execs of the bundled CLIs.
/// `checkleft` is written only when the workspace `REPOBIN.toml` declares it,
/// and then dispatches through the engine-owned repobin (see [`environment`]).
/// Bare Rust tools are refusing launchers only when the workspace uses a
/// Bazel Rust toolchain (see [`rust_tools::sync_refusals`]).
/// A repo that does not declare checkleft keeps PATH behaviour for the bare
/// word. No entry exposes the Boss-tier `bossctl` control surface.
///
/// The engine deliberately keeps `bossctl` off the worker `PATH`: it is
/// the Boss-tier control surface (host registry, agent fleet, engine
/// control) and a worker has no business holding it. Prepending
/// `$BOSS_BIN_DIR` — a whole bundle directory — cannot express that
/// distinction; a launcher dir can, and this constant is what the test
/// suite pins it to.
pub fn launcher_names() -> Vec<&'static str> {
    [BOSS_LAUNCHER_NAME, CUBE_LAUNCHER_NAME, CHECKLEFT_LAUNCHER_NAME]
        .into_iter()
        .chain(rust_tools::BARE_RUST_TOOLS.iter().copied())
        .collect()
}

/// Path / env inputs shared by every engine-binary resolution.
///
/// Grouped so [`resolve_engine_binary`] stays under the clippy argument
/// limit while still exposing the full candidate set (bundle, stable,
/// runfiles, bazel-bin, sibling) to both `boss` and `boss-event`.
#[derive(Debug, Clone, Copy)]
pub struct ResolvePaths<'a> {
    pub engine_path: &'a Path,
    pub workspace_dir: Option<&'a Path>,
    pub env_override: Option<&'a Path>,
    pub boss_bin_dir: Option<&'a Path>,
    /// Engine-installed stable bin dir. Pass `None` for binaries that
    /// are never installed there (notably `boss`); pass `Some` for
    /// `boss-event`, which the engine copies on startup.
    pub stable_bin_dir: Option<&'a Path>,
}

/// Shared resolution of an engine-owned binary by absolute path.
///
/// Order (no `PATH` search):
///
/// 1. `paths.env_override` (caller-controlled; used as-is, including shims).
/// 2. `$boss_bin_dir/<basename>` — installed-mode bundle directory.
/// 3. `$stable_bin_dir/<basename>` when provided (engine-installed copy
///    under the Boss state root; used for `boss-event`, not for `boss`).
/// 4. Bazel runfiles beside the engine binary
///    (`<engine>.runfiles/_main/<runfiles_relpath>`).
/// 5. `<workspace>/bazel-bin/<runfiles_relpath>` when
///    `workspace_dir` is set (engine launched via `bazel run`).
/// 6. Engine-sibling `<engine_dir>/<basename>`.
///
/// When `reject_build_from_source_shim` is true, candidates whose
/// basename (or canonical target basename) is `repobin` are skipped —
/// see [`is_build_from_source_shim`]. Env overrides are never rejected.
pub fn resolve_engine_binary(
    basename: &str,
    runfiles_relpath: &str,
    paths: ResolvePaths<'_>,
    reject_build_from_source_shim: bool,
) -> Option<PathBuf> {
    if let Some(override_path) = paths.env_override {
        // Used as-is: an explicit operator/test override outranks every
        // heuristic, including the shim check.
        return Some(override_path.to_path_buf());
    }

    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(bin_dir) = paths.boss_bin_dir {
        candidates.push(bin_dir.join(basename));
    }
    if let Some(bin_dir) = paths.stable_bin_dir {
        candidates.push(bin_dir.join(basename));
    }

    let mut runfiles_root = paths.engine_path.as_os_str().to_owned();
    runfiles_root.push(".runfiles");
    candidates.push(PathBuf::from(runfiles_root).join("_main").join(runfiles_relpath));

    if let Some(workspace) = paths.workspace_dir {
        candidates.push(workspace.join("bazel-bin").join(runfiles_relpath));
    }
    if let Some(engine_dir) = paths.engine_path.parent() {
        candidates.push(engine_dir.join(basename));
    }

    candidates.into_iter().find(|candidate| {
        candidate.exists() && !(reject_build_from_source_shim && is_build_from_source_shim(candidate))
    })
}

/// Resolve the absolute path of the `boss` CLI that belongs to the
/// running engine.
///
/// Thin wrapper over [`resolve_engine_binary`] with the `boss` basename
/// and runfiles path. Deliberately does **not** consult a stable-bin-dir
/// candidate: nothing installs `boss` there (only `boss-event` is copied
/// at engine startup), so including it would prefer a stale leftover
/// over a current runfiles / bazel-bin build.
///
/// Resolution order:
///
/// 1. `BOSS_CLI_BIN` env override (caller-controlled; used as-is).
/// 2. `$BOSS_BIN_DIR/boss` — installed mode. The macOS app sets
///    `BOSS_BIN_DIR` to `Boss.app/Contents/Resources/bin`, where every
///    bundled CLI lives. Checked ahead of the dev-mode candidates so an
///    installed bundle never falls through to a workspace clone.
/// 3. Bazel runfiles beside the engine binary
///    (`<engine>.runfiles/_main/tools/boss/cli/boss`). Requires the
///    engine `rust_binary` to carry a `data` dep on
///    `//tools/boss/cli:boss`.
/// 4. `<workspace>/bazel-bin/tools/boss/cli/boss` when
///    `BUILD_WORKSPACE_DIRECTORY` is set (engine launched via
///    `bazel run` from a checkout).
/// 5. Engine-sibling `<engine_dir>/boss` (hand-built / cargo layout).
///
/// There is deliberately **no `PATH` fallback**. A `PATH` search is what
/// produced the bug: it finds the user's `~/bin/boss` repobin shim,
/// which builds the CLI from source on every cold cache. Returning
/// `None` and letting the caller write a loudly-failing launcher is
/// strictly better than resolving to something that may take 30 seconds
/// to not work.
///
/// Any candidate that is itself a build-from-source shim is skipped —
/// see [`is_build_from_source_shim`].
pub fn resolve_boss_cli(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    env_override: Option<&Path>,
    boss_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        BOSS_LAUNCHER_NAME,
        BOSS_CLI_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override,
            boss_bin_dir,
            stable_bin_dir: None,
        },
        true,
    )
}

/// Resolve the absolute path of the `cube` CLI that belongs to the
/// running engine. Same candidate order and shim rejection as
/// [`resolve_boss_cli`], with the `cube` basename and runfiles path.
///
/// Ordinary workers previously had no `cube` launcher at all, so a
/// Codex shell snapshot that demoted the bundle dir on `PATH` sent
/// every `cube` invocation through repobin. The launcher written next
/// to `boss` closes that, and [`CUBE_BIN_ENV`] names it explicitly.
pub fn resolve_cube_cli(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    env_override: Option<&Path>,
    boss_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        CUBE_LAUNCHER_NAME,
        CUBE_CLI_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override,
            boss_bin_dir,
            stable_bin_dir: None,
        },
        true,
    )
}

/// [`resolve_cube_cli`] fed from the running engine's own process: its
/// executable path, `BUILD_WORKSPACE_DIRECTORY`, `CUBE_CLI_BIN` and
/// `BOSS_BIN_DIR`.
///
/// Returns `None` when no bundled cube exists; callers must fail rather
/// than substitute a PATH lookup.
pub fn resolve_cube_cli_from_process() -> Option<PathBuf> {
    resolve_cube_cli_for_engine(&std::env::current_exe().unwrap_or_default())
}

/// Resolve cube using the engine path and the shared process environment.
pub fn resolve_cube_cli_for_engine(engine_path: &Path) -> Option<PathBuf> {
    let workspace_dir = std::env::var_os(BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let env_override = std::env::var_os(CUBE_CLI_BIN_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(BOSS_BIN_DIR_ENV).map(PathBuf::from);
    resolve_cube_cli(
        engine_path,
        workspace_dir.as_deref(),
        env_override.as_deref(),
        boss_bin_dir.as_deref(),
    )
}

/// Resolve the absolute path of the `boss-agent-host` binary that belongs to
/// the running engine: the program a coordinator's tmux pane runs to keep its
/// agent alive across engine restarts.
///
/// Same candidate order and shim rejection as [`resolve_boss_cli`], with the
/// `boss-agent-host` basename and runfiles path, so there is no `PATH` search
/// and no stable-bin-dir candidate (nothing installs it there).
///
/// Returns `None` when no bundled host exists; callers must fail rather than
/// substitute a `PATH` lookup. A pane that cannot start its host has to say
/// so, because the host is what makes the session outlive the engine.
pub fn resolve_boss_agent_host(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    env_override: Option<&Path>,
    boss_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        BOSS_AGENT_HOST_BASENAME,
        BOSS_AGENT_HOST_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override,
            boss_bin_dir,
            stable_bin_dir: None,
        },
        true,
    )
}

/// [`resolve_boss_agent_host`] fed from the running engine's own process: its
/// executable path, `BUILD_WORKSPACE_DIRECTORY`, `BOSS_AGENT_HOST_BIN` and
/// `BOSS_BIN_DIR`.
pub fn resolve_boss_agent_host_from_process() -> Option<PathBuf> {
    resolve_boss_agent_host_for_engine(&std::env::current_exe().unwrap_or_default())
}

/// Resolve the host using the engine path and the shared process environment.
pub fn resolve_boss_agent_host_for_engine(engine_path: &Path) -> Option<PathBuf> {
    let workspace_dir = std::env::var_os(BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let env_override = std::env::var_os(BOSS_AGENT_HOST_BIN_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(BOSS_BIN_DIR_ENV).map(PathBuf::from);
    resolve_boss_agent_host(
        engine_path,
        workspace_dir.as_deref(),
        env_override.as_deref(),
        boss_bin_dir.as_deref(),
    )
}

/// Resolve the bundled `claude-agent-acp` adapter that belongs to the running
/// engine. Same candidate order and shim rejection as
/// [`resolve_boss_agent_host`]: no `PATH` search, no stable-bin-dir candidate,
/// and no env override (the coordinator's adapter-command setting is the
/// override and is handled by the caller).
pub fn resolve_claude_agent_acp(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    boss_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        CLAUDE_AGENT_ACP_BASENAME,
        CLAUDE_AGENT_ACP_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override: None,
            boss_bin_dir,
            stable_bin_dir: None,
        },
        true,
    )
}

/// [`resolve_claude_agent_acp`] fed from the running engine's own process.
pub fn resolve_claude_agent_acp_from_process() -> Option<PathBuf> {
    resolve_claude_agent_acp_for_engine(&std::env::current_exe().unwrap_or_default())
}

/// Resolve the adapter using the engine path and the shared process environment
/// (`BUILD_WORKSPACE_DIRECTORY`, `BOSS_BIN_DIR`).
pub fn resolve_claude_agent_acp_for_engine(engine_path: &Path) -> Option<PathBuf> {
    let workspace_dir = std::env::var_os(BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(BOSS_BIN_DIR_ENV).map(PathBuf::from);
    resolve_claude_agent_acp(engine_path, workspace_dir.as_deref(), boss_bin_dir.as_deref())
}

/// Resolve the bundled `codex-agent-acp` adapter that belongs to the running
/// engine. Same candidate order and shim rejection as
/// [`resolve_claude_agent_acp`]: no `PATH` search, no stable-bin-dir candidate,
/// and no env override (the coordinator's adapter-command setting is the
/// override and is handled by the caller).
pub fn resolve_codex_agent_acp(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    boss_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        CODEX_AGENT_ACP_BASENAME,
        CODEX_AGENT_ACP_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override: None,
            boss_bin_dir,
            stable_bin_dir: None,
        },
        true,
    )
}

/// [`resolve_codex_agent_acp`] fed from the running engine's own process.
pub fn resolve_codex_agent_acp_from_process() -> Option<PathBuf> {
    resolve_codex_agent_acp_for_engine(&std::env::current_exe().unwrap_or_default())
}

/// Resolve the Codex adapter using the engine path and the shared process
/// environment (`BUILD_WORKSPACE_DIRECTORY`, `BOSS_BIN_DIR`).
pub fn resolve_codex_agent_acp_for_engine(engine_path: &Path) -> Option<PathBuf> {
    let workspace_dir = std::env::var_os(BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(BOSS_BIN_DIR_ENV).map(PathBuf::from);
    resolve_codex_agent_acp(engine_path, workspace_dir.as_deref(), boss_bin_dir.as_deref())
}

/// Resolve the bundled coordinator `codex-cli` that belongs to the running
/// engine. Same candidate order as [`resolve_codex_agent_acp`]. Named
/// `codex-cli` so it cannot collide with the worker Codex binary.
pub fn resolve_codex_cli(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    boss_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        CODEX_CLI_BASENAME,
        CODEX_CLI_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override: None,
            boss_bin_dir,
            stable_bin_dir: None,
        },
        true,
    )
}

/// [`resolve_codex_cli`] fed from the running engine's own process.
pub fn resolve_codex_cli_from_process() -> Option<PathBuf> {
    resolve_codex_cli_for_engine(&std::env::current_exe().unwrap_or_default())
}

/// Resolve the coordinator Codex CLI using the engine path and the shared
/// process environment (`BUILD_WORKSPACE_DIRECTORY`, `BOSS_BIN_DIR`).
pub fn resolve_codex_cli_for_engine(engine_path: &Path) -> Option<PathBuf> {
    let workspace_dir = std::env::var_os(BUILD_WORKSPACE_DIRECTORY_ENV).map(PathBuf::from);
    let boss_bin_dir = std::env::var_os(BOSS_BIN_DIR_ENV).map(PathBuf::from);
    resolve_codex_cli(engine_path, workspace_dir.as_deref(), boss_bin_dir.as_deref())
}

/// Resolve the absolute path of the `boss-event` shim that belongs to
/// the running engine.
///
/// Thin wrapper over [`resolve_engine_binary`] with the `boss-event`
/// basename and runfiles path. Keeps the same order as the historical
/// in-engine resolver, including the engine-installed stable bin dir
/// (copied at startup so hook paths baked into worker settings.json
/// survive `bazel clean`).
///
/// Resolution order:
///
/// 1. `BOSS_EVENT_BIN` env override (caller-controlled; used as-is).
/// 2. `$BOSS_BIN_DIR/boss-event` — installed-mode path.
/// 3. `stable_bin_dir/boss-event` — the copy installed by the engine at
///    startup into the Boss state root.
/// 4. Bazel runfiles
///    (`<engine>.runfiles/_main/tools/boss/event-shim/boss-event`).
/// 5. `<workspace>/bazel-bin/tools/boss/event-shim/boss-event`.
/// 6. Engine-sibling `<engine_dir>/boss-event`.
///
/// Returns `None` when no candidate resolves. Callers that bake the path
/// into hook commands treat `None` as a hard error (typically panic) —
/// a bare `boss-event` name fails silently under a sanitized PATH.
pub fn resolve_boss_event_binary(
    engine_path: &Path,
    workspace_dir: Option<&Path>,
    env_override: Option<&Path>,
    boss_bin_dir: Option<&Path>,
    stable_bin_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_engine_binary(
        "boss-event",
        BOSS_EVENT_RUNFILES_REL,
        ResolvePaths {
            engine_path,
            workspace_dir,
            env_override,
            boss_bin_dir,
            stable_bin_dir,
        },
        // Same shim rejection as `boss`: a repobin-backed boss-event is
        // not a usable hook binary either.
        true,
    )
}

/// Is `path` a repobin multiplexer rather than a built binary?
///
/// repobin installs its tools as symlinks whose target basename is
/// `repobin`; invoked under any of those names it looks the name up in
/// `REPOBIN.toml` and runs `bazel build` for the mapped target. Such a
/// path must never be handed to a worker as "the boss CLI" — it is a
/// build trigger, not a build.
///
/// Symlinks are followed, so `~/bin/boss -> repobin` is caught. A path
/// that cannot be canonicalised (broken symlink, permission error) is
/// reported as *not* a shim; the caller's `exists()` check already
/// excludes it, and guessing would only add a way to reject a
/// legitimate binary.
/// Body-identical to `is_repobin_multiplexer` in
/// `tools/cube/src/app/checkleft_gate.rs`. Cube cannot depend on this
/// engine crate (it is a standalone CLI with a tighter dependency set);
/// keep the two predicates in lockstep when the shim names change.
pub fn is_build_from_source_shim(path: &Path) -> bool {
    if path
        .file_name()
        .is_some_and(|name| name == REPOBIN_NAME || name == "repobin-shim.sh")
    {
        return true;
    }
    std::fs::canonicalize(path)
        .ok()
        .and_then(|target| {
            target
                .file_name()
                .map(|name| name == REPOBIN_NAME || name == "repobin-shim.sh")
        })
        .unwrap_or(false)
}

/// First executable named `name` on a `PATH`-shaped string, or `None`.
///
/// Does not consult the process `PATH`; the caller passes the environment
/// the command will actually see. Absolute `name` values are returned as-is
/// when they exist.
pub fn resolve_on_path(name: &str, path: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.is_absolute() {
        return candidate.exists().then(|| candidate.to_path_buf());
    }
    for dir in path.split(':') {
        if dir.is_empty() {
            continue;
        }
        let candidate = Path::new(dir).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// If `program` (a first-token argv, possibly an absolute path) would
/// resolve on `path` to a build-from-source shim, return that resolved
/// path. Used by tests and by the PreToolUse guard's documented contract;
/// the runtime guard is the Python in `BOSS_LAUNCH_GUARD_COMMAND`.
pub fn resolves_to_build_from_source_shim(program: &str, path: &str) -> Option<PathBuf> {
    let resolved = resolve_on_path(program, path)?;
    is_build_from_source_shim(&resolved).then_some(resolved)
}

/// Whether `token` names the engine-owned `boss` CLI, including the
/// `"$BOSS_BIN"` / `$BOSS_BIN` form workers are taught and an absolute
/// path whose basename is `boss`.
pub fn is_boss_cli_token(token: &str) -> bool {
    is_named_cli_token(token, BOSS_LAUNCHER_NAME, BOSS_BIN_ENV)
}

/// Whether `token` names the engine-owned `cube` CLI. Same shapes as
/// [`is_boss_cli_token`].
pub fn is_cube_cli_token(token: &str) -> bool {
    is_named_cli_token(token, CUBE_LAUNCHER_NAME, CUBE_BIN_ENV)
}

fn is_named_cli_token(token: &str, basename: &str, env_var: &str) -> bool {
    let token = token.trim_matches(|c| c == '"' || c == '\'');
    if token == basename {
        return true;
    }
    if token == format!("${env_var}") || token == format!("${{{env_var}}}") {
        return true;
    }
    Path::new(token).file_name().is_some_and(|name| name == basename)
}

/// Render the `/bin/sh` launcher written to `<dir>/boss`.
///
/// `resolved` is the output of [`resolve_boss_cli`]. `Some` produces a
/// one-line `exec`; `None` produces a script that explains the situation
/// on stderr and exits 127 (`command not found`) without running
/// anything.
pub fn launcher_script(resolved: Option<&Path>) -> String {
    match resolved {
        Some(target) => format!(
            "#!/bin/sh\n\
             # Generated by the Boss engine for this workspace's worker session.\n\
             # Do not edit. Pins `boss` to the CLI shipped with the engine that\n\
             # spawned this worker, so a build-from-source shim on PATH can never\n\
             # shadow it.\n\
             exec {} \"$@\"\n",
            sh_quote(&target.to_string_lossy())
        ),
        None => {
            // `printf`, not a heredoc: a heredoc makes `sh` create a temp
            // file, which fails outright in a locked-down sandbox — and a
            // launcher whose whole job is to report a failure must not
            // have its own failure mode.
            let lines: Vec<String> = UNRESOLVED_MESSAGE.lines().map(sh_quote).collect();
            format!(
                "#!/bin/sh\n\
                 # Generated by the Boss engine for this workspace's worker session.\n\
                 # Do not edit.\n\
                 printf '%s\\n' {} >&2\n\
                 exit 127\n",
                lines.join(" ")
            )
        }
    }
}

/// Body of the diagnostic printed by the unresolved launcher.
///
/// Deliberately names the failing invocation, the reason, and what a
/// worker should do about it, because the observed failure mode was a
/// worker treating an unreadable 30-second Bazel error as noise and
/// silently skipping the step.
const UNRESOLVED_MESSAGE: &str = "\
boss: unavailable in this worker session.

The Boss engine could not resolve an already-built `boss` CLI when it
spawned this worker, so there is no `boss` to run. This launcher exists
so that fact is immediate and visible: without it, `boss` would fall
through to a build-from-source shim on PATH (repobin), which spends ~30
seconds running `bazel build --remote_download_outputs=toplevel //tools/boss/cli:boss` before it can even
report a failure.

This is NOT something to work around, and it is NOT a reason to skip the
step you were about to run. Report it: say plainly, in your final
response, that `boss` was unavailable and name the command you could not
run. If you were about to run `boss pr status` to decide between
`cube pr create` and `cube pr update`, say so -- that decision is now
being made without it.

For whoever is reading this in an engine log: the engine looked for
$BOSS_CLI_BIN, $BOSS_BIN_DIR/boss, its own runfiles,
$BUILD_WORKSPACE_DIRECTORY/bazel-bin/tools/boss/cli/boss, and its own
sibling directory, and found none of them. Build it
(`bazel build --remote_download_outputs=toplevel //tools/boss/cli:boss`) or set BOSS_CLI_BIN.";

/// Write the per-workspace `boss` launcher, atomically replacing an older
/// launcher with mode 0755. Returns the launcher's absolute path.
///
/// Rewritten unconditionally on every spawn so a worker never inherits a
/// launcher pointing at a previous engine's binary. The write is atomic
/// (temp sibling + `rename`) so a concurrent reader/`exec` of `boss`
/// never observes a truncated file.
///
/// Does not touch a co-located `cube` launcher: [`write_cube_launcher`]
/// owns that file. Every spawn must call [`write_cube_launcher`] so a stale
/// launcher from a previous worker in this workspace cannot linger.
pub fn write_boss_launcher(dir: &Path, resolved: Option<&Path>) -> io::Result<PathBuf> {
    write_launcher(dir, BOSS_LAUNCHER_NAME, &launcher_script(resolved))
}

/// Write the per-workspace `cube` launcher, atomically replacing an older
/// launcher (including a stale derived-PR compose wrapper) with mode 0755.
///
/// `resolved` is the output of [`resolve_cube_cli`]. `Some` produces a
/// one-line `exec` of that absolute path; `None` produces a loudly-failing
/// launcher, same contract as [`write_boss_launcher`]. Every spawn writes it,
/// including when replacing a compose wrapper left by an older engine.
pub fn write_cube_launcher(dir: &Path, resolved: Option<&Path>) -> io::Result<PathBuf> {
    write_launcher(dir, CUBE_LAUNCHER_NAME, &launcher_script(resolved))
}

/// Absolute path of the `boss` launcher inside `dir`.
pub fn boss_bin_in(dir: &Path) -> PathBuf {
    dir.join(BOSS_LAUNCHER_NAME)
}

/// Absolute path of the `cube` launcher inside `dir`.
pub fn cube_bin_in(dir: &Path) -> PathBuf {
    dir.join(CUBE_LAUNCHER_NAME)
}

/// Absolute path of the `checkleft` launcher inside `dir` (present only
/// when [`environment::sync_checkleft_launcher`] wrote one).
pub fn checkleft_bin_in(dir: &Path) -> PathBuf {
    dir.join(CHECKLEFT_LAUNCHER_NAME)
}

fn write_launcher(dir: &Path, launcher_name: &str, script: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(launcher_name);

    // Unique sibling so concurrent writers (different pids / threads)
    // do not clobber each other's temp files before rename.
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = dir.join(format!(".{launcher_name}.{}.{}.tmp", std::process::id(), nanos));

    let result = (|| {
        std::fs::write(&tmp, script)?;
        set_executable(&tmp)?;
        // rename is atomic on the same filesystem; replaces an existing
        // `boss` without an O_TRUNC window that concurrent execs could see.
        std::fs::rename(&tmp, &path)?;
        Ok(path.clone())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn set_executable(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn set_executable(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Single-quote `value` for `/bin/sh`. A path is interpolated into the
/// generated script, so `$`, backticks and embedded quotes must not be
/// evaluable.
fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

#[cfg(test)]
mod launcher_tests;

#[cfg(test)]
mod tests {
    use super::*;

    /// Create an empty executable file at `path`, making parents as needed.
    fn touch_exe(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("candidate has a parent")).expect("mkdir");
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").expect("write");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }
    }

    // ── resolve_boss_cli ────────────────────────────────────────────────────

    #[test]
    fn env_override_wins_over_every_filesystem_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("boss"));
        let override_path = tmp.path().join("elsewhere/boss");

        let resolved = resolve_boss_cli(
            &tmp.path().join("engine"),
            None,
            Some(override_path.as_path()),
            Some(bundle.as_path()),
        );
        assert_eq!(
            resolved.as_deref(),
            Some(override_path.as_path()),
            "BOSS_CLI_BIN must be used as-is, ahead of a present bundle copy"
        );
    }

    #[test]
    fn bundle_bin_dir_wins_over_dev_mode_candidates() {
        // Installed mode must never fall through to a workspace clone.
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        let workspace = tmp.path().join("workspace");
        touch_exe(&bundle.join("boss"));
        touch_exe(&workspace.join("bazel-bin/tools/boss/cli/boss"));

        let resolved = resolve_boss_cli(
            &tmp.path().join("engine"),
            Some(workspace.as_path()),
            None,
            Some(bundle.as_path()),
        );
        assert_eq!(resolved, Some(bundle.join("boss")));
    }

    #[test]
    fn resolves_from_engine_runfiles_in_dev_mode() {
        // `bazel run //tools/boss/engine/core:engine` sets no
        // BOSS_BIN_DIR; the runfiles copy is what saves the worker from
        // PATH-resolving a repobin shim.
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("engine");
        touch_exe(&engine);
        let runfiles = tmp.path().join("engine.runfiles/_main/tools/boss/cli/boss");
        touch_exe(&runfiles);

        assert_eq!(resolve_boss_cli(&engine, None, None, None), Some(runfiles));
    }

    #[test]
    fn resolves_from_workspace_bazel_bin_when_runfiles_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let built = workspace.join("bazel-bin/tools/boss/cli/boss");
        touch_exe(&built);

        assert_eq!(
            resolve_boss_cli(&tmp.path().join("engine"), Some(workspace.as_path()), None, None),
            Some(built)
        );
    }

    #[test]
    fn resolves_engine_sibling_last() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("bin/engine");
        touch_exe(&engine);
        let sibling = tmp.path().join("bin/boss");
        touch_exe(&sibling);

        assert_eq!(resolve_boss_cli(&engine, None, None, None), Some(sibling));
    }

    #[test]
    fn returns_none_rather_than_searching_path() {
        // The whole defect was a PATH search finding ~/bin/boss. With no
        // candidate on disk the answer must be None so the caller writes
        // a loudly-failing launcher.
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(resolve_boss_cli(&tmp.path().join("engine"), None, None, None), None);
    }

    #[test]
    fn does_not_consult_stable_bin_dir() {
        // Nothing installs boss into the stable bin dir; a leftover
        // there must not win over a current runfiles build (and must
        // not be the only candidate that makes resolution "succeed").
        let tmp = tempfile::tempdir().unwrap();
        let stable = tmp.path().join("stable");
        touch_exe(&stable.join("boss"));
        let engine = tmp.path().join("engine");
        touch_exe(&engine);
        let runfiles = tmp.path().join("engine.runfiles/_main/tools/boss/cli/boss");
        touch_exe(&runfiles);

        // resolve_boss_cli has no stable_bin_dir parameter — even with a
        // real file sitting under a stable-like path it is invisible.
        assert_eq!(
            resolve_boss_cli(&engine, None, None, None),
            Some(runfiles),
            "runfiles must win; stable_bin is not a candidate for boss"
        );
        // And with only a stable-like leftover and no real candidates:
        let empty_engine = tmp.path().join("other-engine");
        touch_exe(&empty_engine);
        assert_eq!(
            resolve_boss_cli(&empty_engine, None, None, None),
            None,
            "a leftover under some other bin dir is not consulted"
        );
        // Shared helper with stable_bin still finds it (boss-event path).
        assert_eq!(
            resolve_engine_binary(
                "boss",
                BOSS_CLI_RUNFILES_REL,
                ResolvePaths {
                    engine_path: &empty_engine,
                    workspace_dir: None,
                    env_override: None,
                    boss_bin_dir: None,
                    stable_bin_dir: Some(stable.as_path()),
                },
                true,
            ),
            Some(stable.join("boss")),
        );
    }

    #[cfg(unix)]
    #[test]
    fn skips_a_repobin_symlink_candidate_and_falls_through() {
        // A bin dir whose `boss` is a repobin symlink must be rejected,
        // not handed to the worker, even though it exists.
        let tmp = tempfile::tempdir().unwrap();
        let shimmed = tmp.path().join("home-bin");
        touch_exe(&shimmed.join("repobin"));
        std::os::unix::fs::symlink(shimmed.join("repobin"), shimmed.join("boss")).expect("symlink");

        let engine = tmp.path().join("engine");
        touch_exe(&engine);
        let runfiles = tmp.path().join("engine.runfiles/_main/tools/boss/cli/boss");
        touch_exe(&runfiles);

        let resolved = resolve_boss_cli(&engine, None, None, Some(shimmed.as_path()));
        assert_eq!(
            resolved,
            Some(runfiles),
            "a repobin symlink must be skipped in favour of a real build"
        );
    }

    #[cfg(unix)]
    #[test]
    fn all_candidates_shimmed_resolves_to_none() {
        let tmp = tempfile::tempdir().unwrap();
        let shimmed = tmp.path().join("home-bin");
        touch_exe(&shimmed.join("repobin"));
        std::os::unix::fs::symlink(shimmed.join("repobin"), shimmed.join("boss")).expect("symlink");

        assert_eq!(
            resolve_boss_cli(&tmp.path().join("engine"), None, None, Some(shimmed.as_path())),
            None,
            "resolution must fail rather than return a build-from-source shim"
        );
    }

    // ── resolve_cube_cli ────────────────────────────────────────────────────

    /// A decoy `cube` (a repobin symlink, exactly what `~/bin/cube` is) sitting
    /// on the inherited `PATH` must never be what resolution returns. The
    /// resolver takes no `PATH`, so the bundle copy is the only candidate it can
    /// reach — and a bundle dir that *itself* holds a shim is skipped.
    #[cfg(unix)]
    #[test]
    fn cube_resolves_to_the_bundle_copy_and_never_a_path_decoy() {
        let tmp = tempfile::tempdir().unwrap();
        let decoy_dir = tmp.path().join("home-bin");
        touch_exe(&decoy_dir.join("repobin"));
        std::os::unix::fs::symlink(decoy_dir.join("repobin"), decoy_dir.join("cube")).expect("symlink");
        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("cube"));

        // Even with the decoy dir first on a PATH-shaped string, resolution
        // is by absolute bundle path.
        let path = format!("{}:{}", decoy_dir.display(), bundle.display());
        assert_eq!(
            resolve_on_path("cube", &path).as_deref(),
            Some(decoy_dir.join("cube").as_path()),
            "precondition: a PATH search WOULD find the decoy first"
        );
        assert_eq!(
            resolve_cube_cli(&tmp.path().join("engine"), None, None, Some(bundle.as_path())),
            Some(bundle.join("cube")),
        );
    }

    #[cfg(unix)]
    #[test]
    fn cube_in_a_shimmed_bundle_falls_back_to_runfiles_then_none() {
        let tmp = tempfile::tempdir().unwrap();
        let shimmed = tmp.path().join("home-bin");
        touch_exe(&shimmed.join("repobin"));
        std::os::unix::fs::symlink(shimmed.join("repobin"), shimmed.join("cube")).expect("symlink");
        let engine = tmp.path().join("engine");
        touch_exe(&engine);

        assert_eq!(resolve_cube_cli(&engine, None, None, Some(shimmed.as_path())), None);

        let runfiles = tmp.path().join("engine.runfiles/_main/tools/cube/cube");
        touch_exe(&runfiles);
        assert_eq!(
            resolve_cube_cli(&engine, None, None, Some(shimmed.as_path())),
            Some(runfiles)
        );
    }

    // ── resolve_boss_event_binary ───────────────────────────────────────────

    #[test]
    fn boss_event_prefers_stable_bin_over_runfiles() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("engine");
        touch_exe(&engine);
        let stable = tmp.path().join("stable");
        touch_exe(&stable.join("boss-event"));
        let runfiles = tmp
            .path()
            .join("engine.runfiles/_main/tools/boss/event-shim/boss-event");
        touch_exe(&runfiles);

        assert_eq!(
            resolve_boss_event_binary(&engine, None, None, None, Some(stable.as_path())),
            Some(stable.join("boss-event")),
        );
    }

    #[test]
    fn boss_event_and_boss_share_resolution_order() {
        // Same candidate classes, different basename/runfiles path.
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("boss"));
        touch_exe(&bundle.join("boss-event"));

        assert_eq!(
            resolve_boss_cli(&tmp.path().join("engine"), None, None, Some(bundle.as_path())),
            Some(bundle.join("boss")),
        );
        assert_eq!(
            resolve_boss_event_binary(&tmp.path().join("engine"), None, None, Some(bundle.as_path()), None,),
            Some(bundle.join("boss-event")),
        );
    }

    // ── resolve_boss_agent_host ─────────────────────────────────────────────

    #[test]
    fn agent_host_resolves_from_the_installed_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("boss-agent-host"));
        touch_exe(&bundle.join("boss"));

        assert_eq!(
            resolve_boss_agent_host(&tmp.path().join("engine"), None, None, Some(bundle.as_path())),
            Some(bundle.join("boss-agent-host")),
        );
    }

    #[test]
    fn agent_host_resolves_from_runfiles_then_bazel_bin_then_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("bin/engine");
        touch_exe(&engine);
        let workspace = tmp.path().join("workspace");
        let built = workspace.join("bazel-bin/tools/boss/agent-host/boss-agent-host");
        let sibling = tmp.path().join("bin/boss-agent-host");
        touch_exe(&built);
        touch_exe(&sibling);
        assert_eq!(
            resolve_boss_agent_host(&engine, Some(workspace.as_path()), None, None),
            Some(built.clone())
        );

        let runfiles = tmp
            .path()
            .join("bin/engine.runfiles/_main/tools/boss/agent-host/boss-agent-host");
        touch_exe(&runfiles);
        assert_eq!(
            resolve_boss_agent_host(&engine, Some(workspace.as_path()), None, None),
            Some(runfiles)
        );

        std::fs::remove_file(&built).unwrap();
        std::fs::remove_file(
            tmp.path()
                .join("bin/engine.runfiles/_main/tools/boss/agent-host/boss-agent-host"),
        )
        .unwrap();
        assert_eq!(resolve_boss_agent_host(&engine, None, None, None), Some(sibling));
    }

    #[test]
    fn agent_host_env_override_wins_even_when_the_file_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("boss-agent-host"));
        let override_path = tmp.path().join("elsewhere/host");

        assert_eq!(
            resolve_boss_agent_host(
                &tmp.path().join("engine"),
                None,
                Some(override_path.as_path()),
                Some(bundle.as_path()),
            ),
            Some(override_path),
        );
    }

    #[test]
    fn agent_host_is_none_rather_than_a_path_search() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            resolve_boss_agent_host(&tmp.path().join("engine"), None, None, None),
            None
        );
    }

    #[test]
    fn agent_host_ignores_a_stable_bin_leftover_and_a_repobin_shim() {
        let tmp = tempfile::tempdir().unwrap();
        let shimmed = tmp.path().join("shimmed");
        std::fs::create_dir_all(&shimmed).unwrap();
        touch_exe(&tmp.path().join("repobin"));
        std::os::unix::fs::symlink(tmp.path().join("repobin"), shimmed.join("boss-agent-host")).unwrap();

        assert_eq!(
            resolve_boss_agent_host(&tmp.path().join("engine"), None, None, Some(shimmed.as_path())),
            None
        );
    }

    // ── resolve_claude_agent_acp ────────────────────────────────────────────

    #[test]
    fn claude_agent_acp_resolves_bundle_runfiles_bazel_bin_then_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("bin/engine");
        touch_exe(&engine);
        let workspace = tmp.path().join("workspace");
        let built = workspace.join("bazel-bin/tools/boss/claude-agent-acp/claude-agent-acp");
        let sibling = tmp.path().join("bin/claude-agent-acp");
        touch_exe(&built);
        touch_exe(&sibling);
        assert_eq!(
            resolve_claude_agent_acp(&engine, Some(workspace.as_path()), None),
            Some(built.clone())
        );

        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("claude-agent-acp"));
        assert_eq!(
            resolve_claude_agent_acp(&engine, Some(workspace.as_path()), Some(bundle.as_path())),
            Some(bundle.join("claude-agent-acp"))
        );

        std::fs::remove_file(&built).unwrap();
        assert_eq!(resolve_claude_agent_acp(&engine, None, None), Some(sibling));
    }

    #[test]
    fn claude_agent_acp_is_none_rather_than_a_path_search() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(resolve_claude_agent_acp(&tmp.path().join("engine"), None, None), None);
    }

    // ── resolve_codex_agent_acp / resolve_codex_cli ─────────────────────────

    #[test]
    fn codex_agent_acp_resolves_bundle_runfiles_bazel_bin_then_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("bin/engine");
        touch_exe(&engine);
        let workspace = tmp.path().join("workspace");
        let built = workspace.join("bazel-bin/tools/boss/codex-agent-acp/codex-agent-acp");
        let sibling = tmp.path().join("bin/codex-agent-acp");
        touch_exe(&built);
        touch_exe(&sibling);
        assert_eq!(
            resolve_codex_agent_acp(&engine, Some(workspace.as_path()), None),
            Some(built.clone())
        );

        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("codex-agent-acp"));
        assert_eq!(
            resolve_codex_agent_acp(&engine, Some(workspace.as_path()), Some(bundle.as_path())),
            Some(bundle.join("codex-agent-acp"))
        );

        std::fs::remove_file(&built).unwrap();
        assert_eq!(resolve_codex_agent_acp(&engine, None, None), Some(sibling));
    }

    #[test]
    fn codex_cli_resolves_bundle_then_bazel_bin_as_codex_cli() {
        let tmp = tempfile::tempdir().unwrap();
        let engine = tmp.path().join("bin/engine");
        touch_exe(&engine);
        let workspace = tmp.path().join("workspace");
        let built = workspace.join("bazel-bin/tools/boss/codex-agent-acp/codex-cli");
        touch_exe(&built);
        touch_exe(&tmp.path().join("bin/codex"));
        assert_eq!(
            resolve_codex_cli(&engine, Some(workspace.as_path()), None),
            Some(built.clone())
        );

        let bundle = tmp.path().join("bundle");
        touch_exe(&bundle.join("codex-cli"));
        touch_exe(&bundle.join("codex"));
        assert_eq!(
            resolve_codex_cli(&engine, Some(workspace.as_path()), Some(bundle.as_path())),
            Some(bundle.join("codex-cli"))
        );
    }

    #[test]
    fn codex_agent_acp_and_cli_are_none_rather_than_a_path_search() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(resolve_codex_agent_acp(&tmp.path().join("engine"), None, None), None);
        assert_eq!(resolve_codex_cli(&tmp.path().join("engine"), None, None), None);
    }

    // ── is_build_from_source_shim ───────────────────────────────────────────

    #[test]
    fn a_path_literally_named_repobin_is_a_shim() {
        assert!(is_build_from_source_shim(Path::new("/anywhere/repobin")));
    }

    #[test]
    fn a_path_literally_named_repobin_workspace_shim_is_a_shim() {
        assert!(is_build_from_source_shim(Path::new("/anywhere/repobin-shim.sh")));
    }

    #[test]
    fn a_plain_missing_path_is_not_reported_as_a_shim() {
        assert!(!is_build_from_source_shim(Path::new("/nonexistent/boss")));
    }

    // ── launcher contents ───────────────────────────────────────────────────

    #[test]
    fn resolved_launcher_execs_the_absolute_path() {
        let script = launcher_script(Some(Path::new("/opt/boss/bin/boss")));
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(
            script.contains("exec '/opt/boss/bin/boss' \"$@\""),
            "launcher must exec the resolved absolute path: {script}"
        );
    }

    #[test]
    fn resolved_launcher_quotes_paths_that_would_otherwise_be_evaluated() {
        // A path containing `$(...)`/backticks must not be evaluated by
        // the shell when the launcher runs.
        let script = launcher_script(Some(Path::new("/tmp/a $(rm -rf /) `x`/boss")));
        assert!(
            script.contains("exec '/tmp/a $(rm -rf /) `x`/boss' \"$@\""),
            "path must be single-quoted verbatim: {script}"
        );
    }

    #[test]
    fn resolved_launcher_escapes_embedded_single_quotes() {
        let script = launcher_script(Some(Path::new("/tmp/it's/boss")));
        assert!(
            script.contains(r#"exec '/tmp/it'\''s/boss' "$@""#),
            "embedded quote must be escaped: {script}"
        );
    }

    #[test]
    fn unresolved_launcher_fails_loudly_and_does_not_exit_zero() {
        let script = launcher_script(None);
        assert!(script.contains("exit 127"), "must exit non-zero: {script}");
        assert!(!script.contains("exec "), "must not exec anything: {script}");
        assert!(
            script.contains("boss: unavailable in this worker session."),
            "must name the failure: {script}"
        );
        assert!(
            script.contains("Report it"),
            "must tell the worker to surface it rather than skip the step: {script}"
        );
    }

    #[test]
    fn unresolved_launcher_never_mentions_a_build_from_source_fallback_as_a_remedy() {
        // The worker must not be nudged into invoking repobin by hand.
        let script = launcher_script(None);
        assert!(
            !script.contains("repobin exec"),
            "must not suggest dispatching through repobin: {script}"
        );
    }

    #[test]
    fn unresolved_message_does_not_claim_stable_bin_is_checked() {
        let script = launcher_script(None);
        assert!(
            !script.contains("stable bin"),
            "boss resolution no longer consults the stable bin dir: {script}"
        );
    }

    #[test]
    fn scripts_are_valid_shell() {
        for script in [launcher_script(Some(Path::new("/tmp/boss"))), launcher_script(None)] {
            let mut child = std::process::Command::new("sh")
                .arg("-n")
                .stdin(std::process::Stdio::piped())
                .spawn()
                .expect("sh must be available");
            {
                use std::io::Write;
                child
                    .stdin
                    .as_mut()
                    .expect("stdin")
                    .write_all(script.as_bytes())
                    .expect("write script");
            }
            let status = child.wait().expect("wait");
            assert!(status.success(), "generated launcher must parse: {script}");
        }
    }

    // ── worker launchers ────────────────────────────────────────────────────

    #[test]
    fn writes_boss_without_bossctl() {
        // The Boss-tier / worker-tier distinction: this directory is
        // prepended to the worker's PATH, so anything written here is
        // handed to the worker. `bossctl` must never be.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        write_boss_launcher(&dir, Some(Path::new("/opt/boss/bin/boss"))).expect("write");

        let mut entries: Vec<String> = std::fs::read_dir(&dir)
            .expect("readdir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["boss".to_owned()]);
        environment::write_shell_environment(&dir).expect("write environment");
        for entry in std::fs::read_dir(&dir).expect("readdir") {
            let name = entry.unwrap().file_name();
            assert!(launcher_names().contains(&name.to_str().unwrap()));
        }
        assert!(
            !launcher_names().contains(&"bossctl"),
            "bossctl is Boss-tier and must stay off the worker PATH"
        );
    }

    #[test]
    fn a_repobin_symlink_on_path_is_detected_as_a_shim_invocation() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let repobin = bin.join("repobin");
        std::fs::write(&repobin, b"#!/bin/sh\n").unwrap();
        let boss = bin.join("boss");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&repobin, &boss).unwrap();
        #[cfg(not(unix))]
        std::fs::copy(&repobin, &boss).unwrap();

        let path = format!("{}:/usr/bin", bin.display());
        let hit = resolves_to_build_from_source_shim("boss", &path);
        assert_eq!(hit.as_deref(), Some(boss.as_path()));
        assert!(is_build_from_source_shim(&boss));
    }

    #[test]
    fn a_real_binary_on_path_is_not_a_shim_invocation() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let boss = bin.join("boss");
        std::fs::write(&boss, b"#!/bin/sh\n").unwrap();
        let path = format!("{}:/usr/bin", bin.display());
        assert_eq!(resolves_to_build_from_source_shim("boss", &path), None);
    }

    #[test]
    fn named_cli_tokens_cover_env_var_and_absolute_forms() {
        assert!(is_boss_cli_token("boss"));
        assert!(is_boss_cli_token("\"$BOSS_BIN\""));
        assert!(is_boss_cli_token("$BOSS_BIN"));
        assert!(is_boss_cli_token("${BOSS_BIN}"));
        assert!(is_boss_cli_token("/Applications/Boss.app/Contents/Resources/bin/boss"));
        assert!(!is_boss_cli_token("bossctl"));
        assert!(!is_boss_cli_token("notboss"));

        assert!(is_cube_cli_token("cube"));
        assert!(is_cube_cli_token("\"$CUBE_BIN\""));
        assert!(is_cube_cli_token("$CUBE_BIN"));
        assert!(is_cube_cli_token("/opt/bin/cube"));
        assert!(!is_cube_cli_token("notcube"));
    }

    #[cfg(unix)]
    #[test]
    fn written_launcher_is_executable_and_runs() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("real-boss");
        std::fs::write(&target, "#!/bin/sh\necho ran \"$@\"\n").expect("write target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).expect("chmod");

        let dir = tmp.path().join("bin");
        let launcher = write_boss_launcher(&dir, Some(target.as_path())).expect("write launcher");
        let mode = std::fs::metadata(&launcher).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o755);

        let out = std::process::Command::new(&launcher)
            .args(["pr", "status"])
            .output()
            .expect("run launcher");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ran pr status");
    }

    #[cfg(unix)]
    #[test]
    fn written_unresolved_launcher_exits_127_with_a_message_on_stderr() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        let launcher = write_boss_launcher(&dir, None).expect("write launcher");

        let out = std::process::Command::new(&launcher)
            .args(["pr", "status"])
            .output()
            .expect("run launcher");
        assert_eq!(out.status.code(), Some(127), "must exit 127 (command not found)");
        assert!(out.stdout.is_empty(), "diagnostic belongs on stderr, not stdout");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("boss: unavailable in this worker session."),
            "stderr must name the failure: {stderr}"
        );
    }

    #[test]
    fn rewrites_a_stale_launcher_in_place() {
        // A re-spawn must not inherit a previous engine's target.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        write_boss_launcher(&dir, Some(Path::new("/old/boss"))).expect("first write");
        let launcher = write_boss_launcher(&dir, Some(Path::new("/new/boss"))).expect("second write");

        let body = std::fs::read_to_string(&launcher).expect("read");
        assert!(body.contains("'/new/boss'"), "{body}");
        assert!(!body.contains("'/old/boss'"), "{body}");
    }

    #[test]
    fn atomic_rewrite_leaves_no_temp_sibling() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin");
        write_boss_launcher(&dir, Some(Path::new("/opt/boss"))).expect("write");
        write_boss_launcher(&dir, Some(Path::new("/opt/boss-v2"))).expect("rewrite");

        let mut entries: Vec<String> = std::fs::read_dir(&dir)
            .expect("readdir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(
            entries,
            vec!["boss".to_owned()],
            "temp siblings from atomic write must be cleaned up / renamed away"
        );
    }
}
