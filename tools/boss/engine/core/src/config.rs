use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result, anyhow, bail};

use boss_engine_storage_values::progression::ProgressionSettings;
use boss_engine_utility_model::{self as utility_model, UtilityModel};

use boss_execution_contracts::{DEFAULT_REVIEW_POOL_SIZE, MAX_AUTOMATION_POOL_SIZE, MAX_WORKER_POOL_SIZE};

/// Environment override for the SQLite state database path.
pub const DB_PATH_ENV: &str = "BOSS_DB_PATH";

/// Environment override for the worker events socket path. Read here (to
/// seed [`WorkConfig::events_socket_path`]) and by the `boss-event` shim;
/// nothing else in the engine may re-read it — see the field's doc comment.
pub const EVENTS_SOCKET_ENV: &str = "BOSS_EVENTS_SOCKET";

/// Environment override for the engine frontend (control) socket path.
/// Read here to seed [`WorkConfig::frontend_socket_path`] and by the `boss`
/// CLI's discovery. Downstream spawn must read the bound path off the
/// config, not re-read this env — same isolation rule as [`EVENTS_SOCKET_ENV`].
///
/// Spawn deliberately exports this into every worker pane
/// (`crate::spawn_flow::start_worker`) so `boss` CLI verbs reach the engine
/// that bound the socket. The CLI ranks it above the HOME-derived default
/// (`boss_client::Discovery::from_env`). A pane-launched fixture engine is
/// kept off production by `agent_launch_guard`, not `IsolationPaths`:
/// `EnginePaths::fields()` has no frontend-socket entry because the engine's
/// own bind path comes from `--socket-path`. An inherited production value
/// of this var is indistinguishable from operator intent by presence alone;
/// the launch guard, not the isolation equality rule, is the backstop.
pub const FRONTEND_SOCKET_ENV: &str = "BOSS_SOCKET_PATH";

/// Environment override for the engine pid-file path.
pub const PID_PATH_ENV: &str = "BOSS_ENGINE_PID_PATH";

/// Default value for [`WorkConfig::max_review_cycles`] and the review-cycle
/// threshold; shared with the completion service, so defined below both.
pub use boss_engine_storage_values::pool_policy::{DEFAULT_MAX_REVIEW_CYCLES, DEFAULT_MIN_REVIEW_CHANGED_LINES};

/// Default line threshold for embedding `gh pr diff` output directly in the
/// reviewer's initial prompt. PRs whose diff is at or below this many lines
/// get the diff pre-embedded so the reviewer skips one `gh pr diff` tool
/// call. Set to 0 to disable embedding entirely. Operators can lower this for
/// cost-sensitive deployments or raise it to cover larger PRs.
pub const DEFAULT_MAX_EMBED_DIFF_LINES: u64 = 500;

/// Default value for [`WorkConfig::enable_revision_triggered_reviews`]. ON:
/// a `revision` task (CI-fix, conflict-resolution, operator-filed, or
/// reviewer-spawned) that pushes new commits to its parent PR triggers
/// another automated `pr_review` pass, same as the PR's first push does.
/// This is a 2026-07-01 experiment (gap: revisions previously landed
/// post-review commits with zero re-review) — operators can flip it off via
/// `BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS=false` without a code revert if
/// the extra review cycles prove too slow or costly.
pub const DEFAULT_ENABLE_REVISION_TRIGGERED_REVIEWS: bool = true;

/// Default value for [`WorkConfig::merge_order_stagger_secs`]. **Zero disables
/// the stagger** (the conservative default the design specifies): the
/// non-blocking `merge_order` merge-sequencing relation is always active, but
/// the *optional* bounded dispatch stagger — delaying the "later" sibling of a
/// high-overlap pair by a small window so their diffs interleave less — ships
/// off. Operators opt in via `BOSS_MERGE_ORDER_STAGGER_SECS`. See the
/// merge-conflict-reduction design, Layer 3 / direction 2.
pub const DEFAULT_MERGE_ORDER_STAGGER_SECS: u64 = 0;

/// **Hard cap** on [`WorkConfig::merge_order_stagger_secs`]. The stagger is a
/// small offset (minutes), never "wait until the first sibling merges", so any
/// configured value is clamped to this ceiling at load time. 600s (10 min)
/// bounds the worst-case dispatch delay a misconfiguration can impose.
pub const MAX_MERGE_ORDER_STAGGER_SECS: u64 = 600;

/// Default value for [`WorkConfig::enable_spawn_capability_breaker`]. **ON**
/// by default. History: the breaker (`engine/core/src/spawn_health.rs`, PR
/// #1824) tripped for the first time ever on 2026-07-15 on what turned out
/// to be a benign cause — display sleep + App Nap throttling the app's
/// MainActor, making spawn acks 24-87s late — and latched the entire
/// fleet's dispatch, reviews included, for ~40 minutes until a human
/// manually resumed it. That incident drove the flag to default off
/// between PR #2041 and this change, via `BOSS_ENABLE_SPAWN_CAPABILITY_BREAKER`
/// opt-in only. Two fixes have since landed: the App Nap opt-out (display
/// sleep no longer degrades spawn acks) and the enabled-mode half-open
/// auto-recovery probe (a transient blip self-heals instead of latching), so
/// the breaker's pause is safe to re-enable by default for the genuine
/// app-dead/ghost-pane incident class it was designed for. Operators who
/// need to disable it can still opt out via
/// `BOSS_ENABLE_SPAWN_CAPABILITY_BREAKER=false`. The failure-window
/// tracking, logging, dispatch events, and attention item stay active
/// either way — only the actual dispatch pause (and its automatic recovery
/// machinery) are gated by this flag.
pub const DEFAULT_ENABLE_SPAWN_CAPABILITY_BREAKER: bool = true;

/// Default value for [`WorkConfig::enable_dispatch_ready_bus`]. **OFF** by
/// default. When on, [`crate::coordinator::ExecutionCoordinator::kick`]
/// routes through the engine event bus (`Event::DispatchReady`) instead of
/// latching `scheduling_pending`/`scheduling_active` directly, and a
/// subscriber task re-enters that same double-latch on receipt. This is the
/// first real producer/consumer wiring of the event bus (see
/// `engine-event-bus-event-driven-reconcilers-via-an-in-process-message-queue.md`)
/// and is the highest-risk step in that migration — the flag exists so a
/// bad interaction can be rolled back instantly via
/// `BOSS_ENABLE_DISPATCH_READY_BUS=false` without a revert; `kick()`'s
/// legacy direct-latch path stays in the binary unconditionally for exactly
/// that purpose. The scheduler heartbeat (`spawn_scheduler_heartbeat`)
/// keeps re-kicking every interval regardless of this flag, so even a
/// dropped bus event (the bus is best-effort) self-heals within one
/// heartbeat.
pub const DEFAULT_ENABLE_DISPATCH_READY_BUS: bool = false;

/// Default value for [`WorkConfig::coordinator_model`]. The Boss coordinator
/// session (the macOS app's single always-on Claude Code pane) launches on
/// this model unless overridden. Top-tier models are opt-in only: the
/// coordinator session is always-on and its token cost dominates, so it
/// defaults to `opus` independent of the effort table. Set
/// `BOSS_COORDINATOR_MODEL=fable` to opt an installation back into the
/// higher tier — no code change required.
pub const DEFAULT_COORDINATOR_MODEL: &str = "opus";

/// Environment variable overriding the interactive coordinator model setting.
pub const COORDINATOR_MODEL_ENV: &str = "BOSS_COORDINATOR_MODEL";

/// Environment variable naming the ACP adapter command for the chat-backed
/// coordinator (e.g. `node /path/to/claude-agent-acp/dist/index.js` or
/// `/path/to/claude-agent-acp`). Parsed with shell quoting (`shlex::split`).
/// When unset or blank, preflight resolves the bundled `claude-agent-acp`.
pub const COORDINATOR_ACP_ADAPTER_CMD_ENV: &str = "BOSS_COORDINATOR_ACP_ADAPTER_CMD";

/// Environment override for the orphan-process reaper mode (`off`, `log-only`,
/// or `enforce`). When unset, live feature flags (`orphan_process_reaper` and
/// `orphan_process_reaper_enforce`) decide the mode (`log-only` by default).
pub const ORPHAN_PROCESS_REAPER_MODE_ENV: &str = "BOSS_ORPHAN_PROCESS_REAPER_MODE";

/// Environment override for the workspace Claude scratch-tree sweeper mode
/// (`off`, `log-only`, or `enforce`). When unset, live feature flags
/// (`orphan_scratch_tree_sweep` and `orphan_scratch_tree_sweep_enforce`) decide
/// the mode (`log-only` by default).
pub const ORPHAN_SCRATCH_TREE_SWEEP_MODE_ENV: &str = "BOSS_ORPHAN_SCRATCH_TREE_SWEEP_MODE";

/// Operating mode for the orphan-process reaper and scratch-tree sweeper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReaperMode {
    /// Disabled: neither scans nor logs.
    Off,
    /// Dry-run audit (the default when enabled): records every candidate
    /// process or scratch-tree path with attribution and reason, acting on none.
    #[default]
    LogOnly,
    /// Active cleanup: signals verified orphan processes or deletes unoccupied
    /// scratch trees of unleased/removed workspaces.
    Enforce,
}

impl ReaperMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::LogOnly => "log_only",
            Self::Enforce => "enforce",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" | "0" | "false" | "disabled" => Some(Self::Off),
            "log-only" | "log_only" | "logonly" | "dry-run" | "dry_run" => Some(Self::LogOnly),
            "enforce" | "enforced" => Some(Self::Enforce),
            _ => None,
        }
    }

    pub fn from_flags(enabled: bool, enforce: bool) -> Self {
        if !enabled {
            Self::Off
        } else if enforce {
            Self::Enforce
        } else {
            Self::LogOnly
        }
    }
}

#[derive(Debug, Clone)]
pub struct CubeConfig {
    pub command: String,
    pub args: Vec<String>,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
#[non_exhaustive]
pub struct WorkConfig {
    pub cwd: PathBuf,
    pub db_path: PathBuf,
    /// The worker events socket this engine binds — and therefore the path
    /// baked into every worker's `settings.json` so its `boss-event` hook
    /// shim dials *this* engine.
    ///
    /// Resolved once (from `BOSS_EVENTS_SOCKET`, else the production default)
    /// and, for a test fixture, overwritten by the isolation guard in
    /// `boss_engine::app::run` before the config is frozen — exactly the way
    /// `db_path` is handled. Everything downstream that needs to know where
    /// the engine is listening reads it from here rather than re-deriving it
    /// from the environment: a fixture that isolated its own socket but
    /// handed workers `$BOSS_EVENTS_SOCKET` would send every hook to the
    /// production engine.
    ///
    /// `None` means "this engine binds no events socket" — the in-process
    /// `serve(..., None, ...)` shape used by tests.
    pub events_socket_path: Option<PathBuf>,
    /// Frontend (control) socket this engine binds — the path every worker
    /// pane must see as `BOSS_SOCKET_PATH` so `boss` CLI verbs (`propose`,
    /// `pr status`, …) dial *this* engine.
    ///
    /// Resolved once (from `BOSS_SOCKET_PATH`, else the production default)
    /// and overwritten in `boss_engine::app::run` / `boss_engine::app::serve` with
    /// the socket this process actually binds. Everything downstream that
    /// hands workers a control-socket path reads it from here rather than
    /// re-deriving it from `$HOME` or `$BOSS_SOCKET_PATH`: a Grok worker's
    /// scoped process `HOME` would otherwise make the CLI look for
    /// `engine.sock` inside the sandbox, where the engine has never bound.
    ///
    /// `None` means "this config did not stamp a frontend socket" — in-process
    /// tests that never spawn a worker. Spawn then skips the env export
    /// rather than falling back to production's path.
    pub frontend_socket_path: Option<PathBuf>,
    /// Control-token file this engine wrote — exported to workers as
    /// `BOSS_ENGINE_CONTROL_TOKEN_PATH` so `boss engine stop` / `restart`
    /// from a pane still find the token after `BOSS_SOCKET_PATH` has
    /// switched CLI discovery into its sibling-derivation branch.
    ///
    /// Stamped in `boss_engine::app::serve` from the path `resolve_engine_paths`
    /// resolved (isolation-derived, else `$BOSS_ENGINE_CONTROL_TOKEN_PATH`,
    /// else the production default). Never re-derived from the socket stem:
    /// production writes `engine-control.token`, while sibling derivation
    /// would look for `engine.control-token`.
    ///
    /// `None` skips the export — in-process tests that never spawn a worker.
    pub control_token_path: Option<PathBuf>,
    /// Socket for Boss's private tmux server. Resolved once next to
    /// `db_path` (or overwritten by the isolation guard for a fixture).
    /// Everything downstream that talks to tmux reads it from here rather
    /// than re-deriving it from the environment.
    pub tmux_socket_path: Option<PathBuf>,
    /// Defaults to 1 so test call sites don't need updating when new pool
    /// fields are added.
    #[builder(default = 1)]
    pub worker_pool_size: usize,
    /// Size of the dedicated automation worker pool. Configured via
    /// `BOSS_AUTOMATION_POOL_SIZE`; defaults to [`MAX_AUTOMATION_POOL_SIZE`].
    #[builder(default = 1)]
    pub automation_pool_size: usize,
    /// Size of the dedicated review worker pool. Configured via
    /// `BOSS_REVIEW_POOL_SIZE`; defaults to [`DEFAULT_REVIEW_POOL_SIZE`]
    /// (deliberately small to bound always-Opus review spend).
    #[builder(default = 1)]
    pub review_pool_size: usize,
    /// Maximum number of automated reviewer passes to run per PR.
    /// When a producing task's `review_cycle` reaches this value the engine
    /// skips the next reviewer pass and advances the task to human Review
    /// directly. Configured via `BOSS_MAX_REVIEW_CYCLES`; defaults to
    /// [`DEFAULT_MAX_REVIEW_CYCLES`] (3). Review-cycle-cap design, §7.
    #[builder(default = DEFAULT_MAX_REVIEW_CYCLES)]
    pub max_review_cycles: usize,
    /// Minimum number of changed lines (additions + deletions) required to
    /// trigger a reviewer pass when `last_reviewed_sha` is set. Pushes whose
    /// effective diff (new head vs. last-reviewed head) totals fewer lines
    /// than this threshold are skipped as trivial. Zero (the default) means
    /// skip only when the diff is completely empty; operators can raise it to
    /// also skip small cosmetic pushes. Configured via
    /// `BOSS_MIN_REVIEW_CHANGED_LINES`; defaults to
    /// [`DEFAULT_MIN_REVIEW_CHANGED_LINES`] (0). Review-cycle-cap design, §8.
    #[builder(default = DEFAULT_MIN_REVIEW_CHANGED_LINES)]
    pub min_review_changed_lines: u64,
    /// Maximum diff size (lines) at which the engine pre-embeds the full
    /// `gh pr diff` output in the reviewer's initial prompt. PRs at or below
    /// this threshold skip the reviewer's first `gh pr diff` tool call.
    /// Set to 0 to disable embedding. Configured via
    /// `BOSS_MAX_EMBED_DIFF_LINES`; defaults to
    /// [`DEFAULT_MAX_EMBED_DIFF_LINES`] (500).
    #[builder(default = DEFAULT_MAX_EMBED_DIFF_LINES)]
    pub max_review_embed_diff_lines: u64,
    /// Whether a completed `revision` task that pushed new commits to its
    /// parent PR triggers another automated reviewer pass. ON by default.
    /// Configured via `BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS`; defaults to
    /// [`DEFAULT_ENABLE_REVISION_TRIGGERED_REVIEWS`] (`true`). Kill-switch
    /// for the revision-triggered-review experiment — flip off to fall back
    /// to the legacy "revisions are never re-reviewed" behaviour without a
    /// revert.
    #[builder(default = DEFAULT_ENABLE_REVISION_TRIGGERED_REVIEWS)]
    pub enable_revision_triggered_reviews: bool,
    /// Bounded dispatch stagger for high-overlap `merge_order` sibling pairs
    /// (seconds). When > 0, the "later" side of a `merge_order` pairing whose
    /// "first" side is concurrently in flight has its *first* dispatch delayed
    /// by this many seconds (one-shot), so the two workers' diffs interleave
    /// less. **Never a block and never waits for a merge** — a small offset
    /// only. Zero (the default) disables it. Configured via
    /// `BOSS_MERGE_ORDER_STAGGER_SECS`; hard-capped at
    /// [`MAX_MERGE_ORDER_STAGGER_SECS`]. Design: Layer 3 / direction 2.
    #[builder(default = DEFAULT_MERGE_ORDER_STAGGER_SECS)]
    pub merge_order_stagger_secs: u64,
    /// Whether the spawn-capability circuit breaker (`spawn_health.rs`) is
    /// allowed to actually pause dispatch when it trips. ON by default —
    /// see [`DEFAULT_ENABLE_SPAWN_CAPABILITY_BREAKER`] for the 2026-07-15
    /// incident that motivated defaulting it off between PR #2041 and this
    /// change, and why it is safe to default on again now. Configured via
    /// `BOSS_ENABLE_SPAWN_CAPABILITY_BREAKER`. When `false`, the breaker
    /// still tracks failures, logs, raises its attention item, and emits its
    /// dispatch event on trip — it just never calls `pause_dispatch`.
    #[builder(default = DEFAULT_ENABLE_SPAWN_CAPABILITY_BREAKER)]
    pub enable_spawn_capability_breaker: bool,
    /// Whether the coordinator's `kick()` routes through the event bus
    /// (`Event::DispatchReady`) instead of latching scheduling state
    /// directly. OFF by default — see
    /// [`DEFAULT_ENABLE_DISPATCH_READY_BUS`]. Configured via
    /// `BOSS_ENABLE_DISPATCH_READY_BUS`.
    #[builder(default = DEFAULT_ENABLE_DISPATCH_READY_BUS)]
    pub enable_dispatch_ready_bus: bool,
    /// The limits that bound progression agents (design section 2.6): pool size,
    /// sweep interval, stuck-after grace, cooldown, create budget, run timeout.
    /// Each is configured via a `BOSS_PROGRESSION_*` variable and defaults to the
    /// design's placeholder; they are not yet tuned from measured traffic. See
    /// [`ProgressionSettings`].
    #[builder(default)]
    pub progression: ProgressionSettings,
    /// Model slug the Boss coordinator session launches with, pushed to the
    /// macOS app as `EnginePoolConfig.coordinator_model` on every
    /// `RegisterAppSession`. Configured via `BOSS_COORDINATOR_MODEL`;
    /// defaults to [`DEFAULT_COORDINATOR_MODEL`] (`"opus"`). Set to `fable`
    /// (or any other model slug) to opt a given installation back into a
    /// higher tier without a code change.
    #[builder(default = DEFAULT_COORDINATOR_MODEL.to_owned())]
    pub coordinator_model: String,
    /// Nonblank `BOSS_COORDINATOR_MODEL` environment override when present.
    /// Takes explicit precedence over persisted `coordinator.model` settings.
    pub coordinator_model_env_override: Option<String>,
    /// Optional explicit command line (program + args) for the Claude ACP
    /// adapter used when the coordinator runs on the chat backend. Loaded from
    /// [`COORDINATOR_ACP_ADAPTER_CMD_ENV`]; `None` falls back to finding
    /// the bundled `claude-agent-acp` during chat backend preflight.
    pub coordinator_acp_adapter_cmd: Option<Vec<String>>,
    /// Hub listener, host credentials and server TLS identity. Inert until
    /// listen, credentials directory and TLS cert/key are all set. Test
    /// fixtures isolate this via [`crate::hub::HubConfig::isolate_for_fixture`]
    /// before startup binds a socket.
    #[builder(default)]
    pub hub: crate::hub::HubConfig,
    /// Optional environment override for the orphan-process reaper mode
    /// ([`ORPHAN_PROCESS_REAPER_MODE_ENV`]). `None` defers to live feature
    /// flags (`orphan_process_reaper` / `orphan_process_reaper_enforce`), which
    /// default to [`ReaperMode::LogOnly`].
    pub orphan_process_reaper_mode: Option<ReaperMode>,
    /// Optional environment override for the workspace scratch-tree sweeper
    /// mode ([`ORPHAN_SCRATCH_TREE_SWEEP_MODE_ENV`]). `None` defers to live
    /// feature flags (`orphan_scratch_tree_sweep` /
    /// `orphan_scratch_tree_sweep_enforce`), which default to
    /// [`ReaperMode::LogOnly`].
    pub orphan_scratch_tree_sweep_mode: Option<ReaperMode>,
}

impl WorkConfig {
    pub fn load_from_env() -> Result<Self> {
        Self::load_from(|k| std::env::var_os(k))
    }

    /// Load config from an explicit env lookup rather than the process
    /// environment. Tests call this directly so they never mutate global state.
    pub fn load_from(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let cwd = resolve_runtime_cwd_with(&lookup)?;
        let db_path = match lookup(DB_PATH_ENV) {
            Some(path) => PathBuf::from(path),
            None => default_db_path()?,
        };
        let events_socket_path = match lookup(EVENTS_SOCKET_ENV) {
            Some(path) => Some(PathBuf::from(path)),
            None => boss_log_files::default_events_socket_path(),
        };
        let frontend_socket_path = match lookup(FRONTEND_SOCKET_ENV) {
            Some(path) => Some(PathBuf::from(path)),
            None => boss_log_files::default_frontend_socket_path(),
        };
        let tmux_socket_path = Some(tmux_socket_path_beside_db(&db_path)?);
        // Default to the hard cap so the engine pool tracks the macOS
        // app's slot count (`WorkersWorkspaceModel.workerSlotCount = 8`).
        // A smaller default left slots 5–8 idle while the dispatcher
        // silently no-op'd new work. `BOSS_WORKER_POOL_SIZE` still
        // overrides for callers that genuinely want fewer workers.
        let worker_pool_size = lookup_usize(&lookup, "BOSS_WORKER_POOL_SIZE")?.unwrap_or(MAX_WORKER_POOL_SIZE);
        let automation_pool_size =
            lookup_usize(&lookup, "BOSS_AUTOMATION_POOL_SIZE")?.unwrap_or(MAX_AUTOMATION_POOL_SIZE);
        let review_pool_size = lookup_usize(&lookup, "BOSS_REVIEW_POOL_SIZE")?.unwrap_or(DEFAULT_REVIEW_POOL_SIZE);
        let max_review_cycles = lookup_usize(&lookup, "BOSS_MAX_REVIEW_CYCLES")?.unwrap_or(DEFAULT_MAX_REVIEW_CYCLES);
        let min_review_changed_lines =
            lookup_u64(&lookup, "BOSS_MIN_REVIEW_CHANGED_LINES")?.unwrap_or(DEFAULT_MIN_REVIEW_CHANGED_LINES);
        let max_review_embed_diff_lines =
            lookup_u64(&lookup, "BOSS_MAX_EMBED_DIFF_LINES")?.unwrap_or(DEFAULT_MAX_EMBED_DIFF_LINES);
        let enable_revision_triggered_reviews = lookup_bool(&lookup, "BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS")?
            .unwrap_or(DEFAULT_ENABLE_REVISION_TRIGGERED_REVIEWS);
        // Clamp to the hard cap at load time so no downstream consumer can ever
        // see an out-of-bounds stagger window (defense in depth: the coordinator
        // also treats 0 as "disabled").
        let merge_order_stagger_secs = lookup_u64(&lookup, "BOSS_MERGE_ORDER_STAGGER_SECS")?
            .unwrap_or(DEFAULT_MERGE_ORDER_STAGGER_SECS)
            .min(MAX_MERGE_ORDER_STAGGER_SECS);
        let enable_spawn_capability_breaker = lookup_bool(&lookup, "BOSS_ENABLE_SPAWN_CAPABILITY_BREAKER")?
            .unwrap_or(DEFAULT_ENABLE_SPAWN_CAPABILITY_BREAKER);
        let enable_dispatch_ready_bus =
            lookup_bool(&lookup, "BOSS_ENABLE_DISPATCH_READY_BUS")?.unwrap_or(DEFAULT_ENABLE_DISPATCH_READY_BUS);
        let progression = load_progression_settings(&lookup)?;
        let coordinator_model_env_override = lookup_string(&lookup, COORDINATOR_MODEL_ENV)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        let coordinator_model = coordinator_model_env_override
            .clone()
            .unwrap_or_else(|| DEFAULT_COORDINATOR_MODEL.to_owned());
        let coordinator_acp_adapter_cmd = match lookup_string(&lookup, COORDINATOR_ACP_ADAPTER_CMD_ENV) {
            Some(raw) if !raw.trim().is_empty() => {
                let (program, args) = parse_command_line(COORDINATOR_ACP_ADAPTER_CMD_ENV, raw)?;
                Some(std::iter::once(program).chain(args).collect())
            }
            _ => None,
        };
        let orphan_process_reaper_mode = lookup_reaper_mode(&lookup, ORPHAN_PROCESS_REAPER_MODE_ENV)?;
        let orphan_scratch_tree_sweep_mode = lookup_reaper_mode(&lookup, ORPHAN_SCRATCH_TREE_SWEEP_MODE_ENV)?;
        Ok(WorkConfig::builder()
            .cwd(cwd)
            .db_path(db_path)
            .maybe_events_socket_path(events_socket_path)
            .maybe_frontend_socket_path(frontend_socket_path)
            .maybe_tmux_socket_path(tmux_socket_path)
            .worker_pool_size(worker_pool_size)
            .automation_pool_size(automation_pool_size)
            .review_pool_size(review_pool_size)
            .max_review_cycles(max_review_cycles)
            .min_review_changed_lines(min_review_changed_lines)
            .max_review_embed_diff_lines(max_review_embed_diff_lines)
            .enable_revision_triggered_reviews(enable_revision_triggered_reviews)
            .merge_order_stagger_secs(merge_order_stagger_secs)
            .enable_spawn_capability_breaker(enable_spawn_capability_breaker)
            .enable_dispatch_ready_bus(enable_dispatch_ready_bus)
            .progression(progression)
            .coordinator_model(coordinator_model)
            .maybe_coordinator_model_env_override(coordinator_model_env_override)
            .maybe_coordinator_acp_adapter_cmd(coordinator_acp_adapter_cmd)
            .hub(crate::hub::HubConfig::load_from(&lookup)?)
            .maybe_orphan_process_reaper_mode(orphan_process_reaper_mode)
            .maybe_orphan_scratch_tree_sweep_mode(orphan_scratch_tree_sweep_mode)
            .build())
    }

    /// Socket this engine's tmux handle must target. Falls back to the file
    /// beside `db_path` when the field was left unset (test builders that
    /// build a `WorkConfig` directly rather than through
    /// [`WorkConfig::load_from`]).
    ///
    /// Panics if `db_path` has no usable parent directory (e.g. `:memory:`)
    /// — see [`tmux_socket_path_beside_db`]. A production `db_path` always
    /// has one; this can only fire for a test-only `WorkConfig` that both
    /// left `tmux_socket_path` unset AND used a parentless `db_path`, and a
    /// loud panic is exactly what such a test needs instead of silently
    /// resolving production's tmux socket.
    pub fn resolved_tmux_socket_path(&self) -> PathBuf {
        self.tmux_socket_path.clone().unwrap_or_else(|| {
            tmux_socket_path_beside_db(&self.db_path)
                .unwrap_or_else(|err| panic!("cannot resolve a tmux socket path for this WorkConfig: {err:#}"))
        })
    }
}

/// `<db_path's parent>/tmux.sock` — the production layout next to `state.db`.
///
/// Errors — never silently falls back to
/// [`boss_log_files::default_tmux_socket_path`] — when `db_path` has no
/// usable parent directory (e.g. `":memory:"`, used by ~150 test call sites
/// as a `db_path`). A path that cannot be scoped beside `db_path` must fail
/// loudly instead of quietly becoming the shared production tmux socket.
pub fn tmux_socket_path_beside_db(db_path: &Path) -> Result<PathBuf> {
    match db_path.parent().filter(|parent| !parent.as_os_str().is_empty()) {
        Some(root) => Ok(root.join(boss_log_files::TMUX_SOCKET_FILENAME)),
        None => bail!(
            "cannot derive a tmux socket path beside db_path {db_path:?}: it has no usable parent directory \
             (e.g. \":memory:\" or a bare filename). Set WorkConfig::tmux_socket_path explicitly instead of \
             relying on this fallback."
        ),
    }
}

/// Read the progression limits from `BOSS_PROGRESSION_*`. Absent variables keep
/// the design's placeholders; a zero or unparsable value is an error, since a
/// zero grace, cooldown or interval would make the sweep fire on every item at
/// once. Runtime calibration derives the sweep cadence from the effective
/// stuck grace; an explicit sweep interval still takes precedence.
fn load_progression_settings(lookup: &impl Fn(&str) -> Option<OsString>) -> Result<ProgressionSettings> {
    let defaults = ProgressionSettings::default();
    let positive = |name: &str| -> Result<Option<u64>> {
        match lookup_u64(lookup, name)? {
            Some(0) => bail!("{name} must be greater than zero"),
            other => Ok(other),
        }
    };
    let secs = |name: &str, default: i64| -> Result<i64> {
        positive(name)?.map_or(Ok(default), |value| {
            i64::try_from(value).map_err(|_| anyhow!("{name} is too large: {value}"))
        })
    };
    let pool_size = lookup_usize(lookup, "BOSS_PROGRESSION_POOL_SIZE")?.unwrap_or(defaults.pool_size);
    if pool_size == 0 {
        bail!("BOSS_PROGRESSION_POOL_SIZE must be greater than zero");
    }
    let mut overrides = 0;
    for setting in boss_engine_storage_values::progression::CALIBRATED_SETTINGS {
        if lookup(&format!("BOSS_PROGRESSION_{}", setting.key.to_uppercase())).is_some() {
            overrides |= setting.override_bit;
        }
    }
    Ok(ProgressionSettings::builder()
        .explicit_overrides(overrides)
        .remind_after_secs(positive("BOSS_PROGRESSION_REMIND_AFTER_SECS")?.unwrap_or(defaults.remind_after_secs))
        .maybe_expected_questions_per_week(
            lookup_u64(lookup, "BOSS_PROGRESSION_EXPECTED_QUESTIONS_PER_WEEK")?
                .map(u32::try_from)
                .transpose()?,
        )
        .pool_size(pool_size)
        .sweep_interval_secs(positive("BOSS_PROGRESSION_SWEEP_INTERVAL_SECS")?.unwrap_or(defaults.sweep_interval_secs))
        .stuck_after_secs(secs("BOSS_PROGRESSION_STUCK_AFTER_SECS", defaults.stuck_after_secs)?)
        .cooldown_secs(secs("BOSS_PROGRESSION_COOLDOWN_SECS", defaults.cooldown_secs)?)
        .max_creates_per_item_window(positive("BOSS_PROGRESSION_MAX_CREATES_PER_ITEM_WINDOW")?.map_or(
            Ok(defaults.max_creates_per_item_window),
            |value| {
                u32::try_from(value).map_err(|_| anyhow!("BOSS_PROGRESSION_MAX_CREATES_PER_ITEM_WINDOW is too large"))
            },
        )?)
        .max_creates_window_secs(secs(
            "BOSS_PROGRESSION_MAX_CREATES_WINDOW_SECS",
            defaults.max_creates_window_secs,
        )?)
        .run_timeout_secs(positive("BOSS_PROGRESSION_RUN_TIMEOUT_SECS")?.unwrap_or(defaults.run_timeout_secs))
        .build())
}

fn lookup_usize(lookup: impl Fn(&str) -> Option<OsString>, name: &str) -> Result<Option<usize>> {
    match lookup(name) {
        None => Ok(None),
        Some(val) => {
            let raw = val.to_string_lossy().into_owned();
            raw.parse::<usize>()
                .with_context(|| format!("could not parse {name}: {raw}"))
                .map(Some)
        }
    }
}

fn lookup_u64(lookup: impl Fn(&str) -> Option<OsString>, name: &str) -> Result<Option<u64>> {
    match lookup(name) {
        None => Ok(None),
        Some(val) => {
            let raw = val.to_string_lossy().into_owned();
            raw.parse::<u64>()
                .with_context(|| format!("could not parse {name}: {raw}"))
                .map(Some)
        }
    }
}

fn lookup_string(lookup: impl Fn(&str) -> Option<OsString>, name: &str) -> Option<String> {
    lookup(name).map(|val| val.to_string_lossy().into_owned())
}

fn lookup_bool(lookup: impl Fn(&str) -> Option<OsString>, name: &str) -> Result<Option<bool>> {
    match lookup(name) {
        None => Ok(None),
        Some(val) => {
            let raw = val.to_string_lossy().into_owned();
            match raw.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok(Some(true)),
                "0" | "false" | "no" | "off" => Ok(Some(false)),
                _ => bail!("could not parse {name}: {raw} (expected true/false)"),
            }
        }
    }
}

fn lookup_reaper_mode(lookup: impl Fn(&str) -> Option<OsString>, name: &str) -> Result<Option<ReaperMode>> {
    let Some(val) = lookup(name) else {
        return Ok(None);
    };
    let raw = val.to_string_lossy();
    if raw.trim().is_empty() {
        return Ok(None);
    }
    ReaperMode::parse(&raw)
        .map(Some)
        .ok_or_else(|| anyhow!("could not parse {name}: {raw} (expected off, log-only, or enforce)"))
}

/// The `ANTHROPIC_API_KEY` the engine was launched with. Read independently of
/// [`AgentConfig`] so a cube-resolution failure cannot hide an exported key.
fn anthropic_api_key_from_env() -> Option<String> {
    std::env::var("ANTHROPIC_API_KEY").ok()
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub anthropic_api_key: Option<String>,
    pub cube: CubeConfig,
    pub cwd: PathBuf,
}

impl AgentConfig {
    pub fn load_from_env(work: &WorkConfig) -> Result<Self> {
        Self::load_for_engine(work, &std::env::current_exe()?)
    }

    fn load_for_engine(work: &WorkConfig, engine_path: &Path) -> Result<Self> {
        let anthropic_api_key = anthropic_api_key_from_env();

        let (cube_command, cube_args) = match std::env::var("BOSS_CUBE_CMD") {
            Ok(command) => parse_command_line("BOSS_CUBE_CMD", command)?,
            Err(_) => (
                boss_engine_worker_bin::resolve_cube_cli_for_engine(engine_path)
                    .context("no bundled cube found; set CUBE_CLI_BIN to an executable path")?
                    .to_string_lossy()
                    .into_owned(),
                Vec::new(),
            ),
        };
        tracing::info!(command = cube_command, "cube command configured");

        Ok(Self {
            anthropic_api_key,
            cube: CubeConfig {
                command: cube_command,
                args: cube_args,
            },
            cwd: work.cwd.clone(),
        })
    }
}

#[derive(Debug)]
pub struct RuntimeConfig {
    pub work: WorkConfig,
    agent_cell: OnceLock<Arc<AgentConfig>>,
    /// Lazily-resolved [`UtilityModel`] provider — where the engine's *own*
    /// short inference calls (live status, pane title, attentions backstop,
    /// comment intent, Planner) get their endpoint, model and credential.
    ///
    /// Deliberately a separate cell from `agent_cell`: the utility provider is
    /// an orthogonal axis to any work item's driver, configured independently
    /// (`BOSS_UTILITY_MODEL_PROVIDER`), so a work item on a non-Claude driver
    /// still gets its live status summarised by whatever the engine is
    /// pointed at. See `boss_engine_utility_model`'s crate docs.
    utility_cell: OnceLock<Arc<dyn UtilityModel>>,
}

impl RuntimeConfig {
    pub fn load_from_env() -> Result<Self> {
        Ok(Self {
            work: WorkConfig::load_from_env()?,
            agent_cell: OnceLock::new(),
            utility_cell: OnceLock::new(),
        })
    }

    pub fn from_parts(work: WorkConfig, agent: Option<AgentConfig>) -> Self {
        let cell = OnceLock::new();
        if let Some(agent) = agent {
            let _ = cell.set(Arc::new(agent));
        }
        Self {
            work,
            agent_cell: cell,
            utility_cell: OnceLock::new(),
        }
    }

    /// Return a copy of this config with `work` replaced, carrying over any
    /// already-resolved [`AgentConfig`] so the swap doesn't force a second
    /// (fallible, env-reading) agent load.
    ///
    /// Used by `serve` to stamp the events-socket path it actually bound onto
    /// the config an in-process caller supplied without one.
    pub fn with_work(&self, work: WorkConfig) -> Self {
        let cell = OnceLock::new();
        if let Some(agent) = self.agent_cell.get() {
            let _ = cell.set(agent.clone());
        }
        let utility = OnceLock::new();
        if let Some(provider) = self.utility_cell.get() {
            let _ = utility.set(provider.clone());
        }
        Self {
            work,
            agent_cell: cell,
            utility_cell: utility,
        }
    }

    pub fn agent(&self) -> Result<Arc<AgentConfig>> {
        if let Some(agent) = self.agent_cell.get() {
            return Ok(agent.clone());
        }
        let loaded = AgentConfig::load_from_env(&self.work)?;
        let arc = Arc::new(loaded);
        match self.agent_cell.set(arc.clone()) {
            Ok(()) => Ok(arc),
            Err(_) => Ok(self.agent_cell.get().expect("OnceLock set after failed insert").clone()),
        }
    }

    /// The Anthropic API key, independent of cube resolution: a missing
    /// bundled cube makes [`Self::agent`] fail but must not make an exported
    /// key look unset.
    pub fn anthropic_api_key(&self) -> Option<String> {
        match self.agent_cell.get() {
            Some(agent) => agent.anthropic_api_key.clone(),
            None => anthropic_api_key_from_env(),
        }
    }

    /// The [`UtilityModel`] provider for the engine's own inference calls.
    ///
    /// Infallible on purpose — provider selection never fails, it falls back
    /// visibly (see [`utility_model::select`]). A *missing credential* is
    /// reported later, per task, by [`UtilityModel::resolve`], which is what
    /// lets one feature work while another is unconfigured.
    ///
    /// The Anthropic provider is seeded with the already-loaded
    /// `ANTHROPIC_API_KEY` snapshot so an in-process engine built via
    /// [`Self::from_parts`] with an injected key resolves the same way a
    /// production one does. A failure to load `AgentConfig` is not fatal here:
    /// the provider falls back to reading the env var itself.
    ///
    /// Callers that must not hit the network (unit tests) should install a
    /// keyless provider via [`Self::set_utility_model`] before the first
    /// `utility_model()` call — `from_parts(work, None)` alone still lazy-
    /// loads credentials from the process environment on first use.
    pub fn utility_model(&self) -> Arc<dyn UtilityModel> {
        if let Some(provider) = self.utility_cell.get() {
            return provider.clone();
        }
        let base_api_key = self.anthropic_api_key();
        let selection = utility_model::select(base_api_key);
        selection.log();
        let provider = selection.provider;
        match self.utility_cell.set(provider.clone()) {
            Ok(()) => provider,
            Err(_) => self
                .utility_cell
                .get()
                .expect("OnceLock set after failed insert")
                .clone(),
        }
    }

    /// Engine startup: make `wrap(provider)` the provider every consumer of
    /// this config gets, where `provider` is `provider` or the environment's
    /// selection. Must run before the first [`Self::utility_model`] call; a
    /// provider already installed by then stays for later callers, and only
    /// the returned handle is wrapped.
    pub fn install_utility_model(
        &self,
        provider: Option<Arc<dyn UtilityModel>>,
        wrap: impl FnOnce(Arc<dyn UtilityModel>) -> Arc<dyn UtilityModel>,
    ) -> Arc<dyn UtilityModel> {
        let provider = provider
            .or_else(|| self.utility_cell.get().cloned())
            .unwrap_or_else(|| {
                let selection = utility_model::select(self.anthropic_api_key());
                selection.log();
                selection.provider
            });
        let wrapped = wrap(provider);
        self.set_utility_model(wrapped.clone());
        wrapped
    }

    /// Install a [`UtilityModel`] provider before the first
    /// [`Self::utility_model`] call. Used by tests to inject a keyless
    /// (or mock) provider so spawn / live-status / pane-summary paths never
    /// issue real network requests when `ANTHROPIC_API_KEY` is set in the
    /// process environment. No-op if a provider is already installed.
    pub fn set_utility_model(&self, provider: Arc<dyn UtilityModel>) {
        let _ = self.utility_cell.set(provider);
    }
}

fn parse_command_line(env_var: &str, command_line: String) -> Result<(String, Vec<String>)> {
    let parts = shlex::split(&command_line).with_context(|| format!("could not parse {env_var}: {command_line}"))?;

    let Some((command, args)) = parts.split_first() else {
        bail!("{env_var} resolved to an empty command");
    };

    Ok((command.clone(), args.to_vec()))
}

fn resolve_runtime_cwd_with(lookup: impl Fn(&str) -> Option<OsString>) -> Result<PathBuf> {
    if let Some(path) = lookup("BUILD_WORKSPACE_DIRECTORY") {
        let candidate = PathBuf::from(path);
        if candidate.is_dir() {
            return Ok(candidate);
        }
    }

    std::env::current_dir().context("failed to resolve current working directory")
}

fn default_db_path() -> Result<PathBuf> {
    let Some(path) = boss_log_files::default_state_db_path() else {
        bail!("HOME must be set to derive the default Boss database path");
    };

    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_COORDINATOR_MODEL, DEFAULT_ENABLE_DISPATCH_READY_BUS, DEFAULT_ENABLE_REVISION_TRIGGERED_REVIEWS,
        DEFAULT_ENABLE_SPAWN_CAPABILITY_BREAKER, DEFAULT_MAX_EMBED_DIFF_LINES, DEFAULT_MAX_REVIEW_CYCLES,
        DEFAULT_MERGE_ORDER_STAGGER_SECS, DEFAULT_MIN_REVIEW_CHANGED_LINES, DEFAULT_REVIEW_POOL_SIZE,
        MAX_AUTOMATION_POOL_SIZE, MAX_MERGE_ORDER_STAGGER_SECS, MAX_WORKER_POOL_SIZE, WorkConfig,
        tmux_socket_path_beside_db,
    };
    use std::ffi::OsString;
    use std::path::Path;

    #[test]
    fn missing_bundled_cube_rejects_config_without_running_path_decoy() {
        use std::os::unix::fs::PermissionsExt;
        let _lock = crate::driver::grok::GROK_HOMES_ENV_TEST_LOCK
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        struct Restore(Vec<(&'static str, Option<OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    unsafe {
                        match value {
                            Some(value) => std::env::set_var(key, value),
                            None => std::env::remove_var(key),
                        }
                    }
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("decoy-ran");
        let decoy = dir.path().join("cube");
        std::fs::write(&decoy, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).unwrap();
        let keys = [
            "PATH",
            "BOSS_CUBE_CMD",
            "CUBE_CLI_BIN",
            "BOSS_BIN_DIR",
            "BUILD_WORKSPACE_DIRECTORY",
            "ANTHROPIC_API_KEY",
        ];
        let _restore = Restore(keys.iter().map(|&key| (key, std::env::var_os(key))).collect());
        for key in keys {
            unsafe { std::env::remove_var(key) };
        }
        let inherited_path = std::env::join_paths(
            std::iter::once(dir.path().to_path_buf())
                .chain(_restore.0[0].1.as_ref().into_iter().flat_map(std::env::split_paths)),
        )
        .unwrap();
        unsafe {
            std::env::set_var("PATH", inherited_path);
            std::env::set_var("ANTHROPIC_API_KEY", "sk-test-independent");
        };
        let work = WorkConfig::load_from(|key| match key {
            "BOSS_DB_PATH" => Some(dir.path().join("state.db").into_os_string()),
            _ => None,
        })
        .unwrap();
        // A synthetic engine path has neither runfiles nor sibling binaries.
        let engine = dir.path().join("missing/engine");
        let error = super::AgentConfig::load_for_engine(&work, &engine).unwrap_err();
        assert!(error.to_string().contains("no bundled cube found"), "{error:#}");
        assert!(!marker.exists(), "PATH cube must never be invoked");
        // The cube failure must not null out the unrelated API key.
        let runtime = super::RuntimeConfig::from_parts(work, None);
        assert_eq!(runtime.anthropic_api_key().as_deref(), Some("sk-test-independent"));
    }

    #[test]
    fn prefers_bazel_workspace_directory_when_present() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path().join("state.db");
        // Can't use env_map here because tempdir paths are runtime values,
        // so build the closure directly.
        let config = WorkConfig::load_from(|k| match k {
            "BUILD_WORKSPACE_DIRECTORY" => Some(OsString::from(tempdir.path())),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.cwd, tempdir.path());
        assert_eq!(
            config.resolved_tmux_socket_path(),
            tempdir.path().join(boss_log_files::TMUX_SOCKET_FILENAME)
        );
    }

    #[test]
    fn frontend_socket_path_reads_boss_socket_path_override() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path().join("state.db");
        let socket = tempdir.path().join("fixture.sock");
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            "BOSS_SOCKET_PATH" => Some(OsString::from(&socket)),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.frontend_socket_path.as_deref(), Some(socket.as_path()));
    }

    /// `WorkConfig::load_from` must default to the hard cap
    /// (`MAX_WORKER_POOL_SIZE`) when `BOSS_WORKER_POOL_SIZE` is absent,
    /// matching the macOS app's slot count. A lower default left
    /// slots 5–8 unallocated and silently dropped any drag-to-Doing
    /// dispatch once slots 1–4 were busy.
    #[test]
    fn worker_pool_size_defaults_to_max_when_env_unset() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.worker_pool_size, MAX_WORKER_POOL_SIZE);
    }

    // Default-and-override are checked in a single test (rather than the
    // two-test pattern) so the two cases can't run in parallel and race on
    // the shared process-global `BOSS_AUTOMATION_POOL_SIZE`: `config::tests`
    // all land in the multi-threaded `engine_lib_test_rest` shard. (Same
    // rationale as `review_pool_size_defaults_and_reads_from_env` below.)
    #[test]
    fn automation_pool_size_defaults_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → falls back to the max default.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.automation_pool_size, MAX_AUTOMATION_POOL_SIZE);

        // Set → the env value wins.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_AUTOMATION_POOL_SIZE" => Some(OsString::from("2")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.automation_pool_size, 2);
    }

    #[test]
    fn review_pool_size_defaults_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → falls back to the small default.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.review_pool_size, DEFAULT_REVIEW_POOL_SIZE);

        // Present → the explicit value wins.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_REVIEW_POOL_SIZE" => Some(OsString::from("1")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.review_pool_size, 1);
    }

    #[test]
    fn min_review_changed_lines_defaults_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.min_review_changed_lines, DEFAULT_MIN_REVIEW_CHANGED_LINES);

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_MIN_REVIEW_CHANGED_LINES" => Some(OsString::from("10")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.min_review_changed_lines, 10);
    }

    #[test]
    fn max_review_cycles_defaults_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → falls back to the hardcoded default (3).
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.max_review_cycles, DEFAULT_MAX_REVIEW_CYCLES);

        // Present → the explicit value wins.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_MAX_REVIEW_CYCLES" => Some(OsString::from("5")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.max_review_cycles, 5);
    }

    #[test]
    fn max_embed_diff_lines_defaults_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.max_review_embed_diff_lines, DEFAULT_MAX_EMBED_DIFF_LINES);

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_MAX_EMBED_DIFF_LINES" => Some(OsString::from("200")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.max_review_embed_diff_lines, 200);
    }

    #[test]
    fn enable_revision_triggered_reviews_defaults_on_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → defaults ON.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(
            config.enable_revision_triggered_reviews,
            DEFAULT_ENABLE_REVISION_TRIGGERED_REVIEWS
        );
        assert!(config.enable_revision_triggered_reviews, "kill-switch defaults ON");

        // Explicit "false" → the kill-switch flips off.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS" => Some(OsString::from("false")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert!(!config.enable_revision_triggered_reviews);

        // Explicit "1" → also accepted as true.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS" => Some(OsString::from("1")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert!(config.enable_revision_triggered_reviews);
    }

    #[test]
    fn merge_order_stagger_secs_defaults_off_reads_env_and_clamps_to_cap() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → defaults OFF (0).
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.merge_order_stagger_secs, DEFAULT_MERGE_ORDER_STAGGER_SECS);
        assert_eq!(config.merge_order_stagger_secs, 0, "stagger defaults off");

        // A modest value within the cap is honored verbatim.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_MERGE_ORDER_STAGGER_SECS" => Some(OsString::from("90")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.merge_order_stagger_secs, 90);

        // An over-cap value is hard-clamped to the ceiling (never unbounded).
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_MERGE_ORDER_STAGGER_SECS" => Some(OsString::from("100000")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.merge_order_stagger_secs, MAX_MERGE_ORDER_STAGGER_SECS);
    }

    #[test]
    fn enable_spawn_capability_breaker_defaults_on_and_reads_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → defaults ON: the App Nap opt-out and half-open
        // auto-recovery probe make the dispatch pause safe again for the
        // genuine app-dead/ghost-pane incident class it was designed for.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(
            config.enable_spawn_capability_breaker,
            DEFAULT_ENABLE_SPAWN_CAPABILITY_BREAKER
        );
        assert!(config.enable_spawn_capability_breaker, "breaker defaults on");

        // Explicit "false" opts out.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_SPAWN_CAPABILITY_BREAKER" => Some(OsString::from("false")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert!(!config.enable_spawn_capability_breaker);

        // Explicit "1" is also accepted as true.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_SPAWN_CAPABILITY_BREAKER" => Some(OsString::from("1")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert!(config.enable_spawn_capability_breaker);
    }

    #[test]
    fn enable_dispatch_ready_bus_defaults_off_and_reads_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        // Absent → defaults OFF: `kick()` keeps its legacy direct-latch
        // path unconditionally, so the bus wiring is opt-in only.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.enable_dispatch_ready_bus, DEFAULT_ENABLE_DISPATCH_READY_BUS);
        assert!(!config.enable_dispatch_ready_bus, "dispatch-ready bus defaults off");

        // Explicit "true" opts in.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_DISPATCH_READY_BUS" => Some(OsString::from("true")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert!(config.enable_dispatch_ready_bus);

        // Explicit "0" is also accepted as false.
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_DISPATCH_READY_BUS" => Some(OsString::from("0")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert!(!config.enable_dispatch_ready_bus);
    }

    #[test]
    fn enable_revision_triggered_reviews_rejects_unparseable_value() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        let err = WorkConfig::load_from(|k| match k {
            "BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS" => Some(OsString::from("maybe")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect_err("unparseable bool must error");
        assert!(err.to_string().contains("BOSS_ENABLE_REVISION_TRIGGERED_REVIEWS"));
    }

    /// The coordinator model must default to `opus` (top-tier models are
    /// opt-in only) and stay overridable via `BOSS_COORDINATOR_MODEL` so an
    /// installation can opt back into Fable without a code change.
    #[test]
    fn coordinator_model_defaults_to_opus_and_reads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.coordinator_model, DEFAULT_COORDINATOR_MODEL);
        assert_eq!(config.coordinator_model, "opus");
        assert_eq!(config.coordinator_model_env_override, None);

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_COORDINATOR_MODEL" => Some(OsString::from("fable")),
            "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
            _ => None,
        })
        .expect("config loads");
        assert_eq!(config.coordinator_model, "fable");
        assert_eq!(config.coordinator_model_env_override.as_deref(), Some("fable"));
    }

    /// A blank or whitespace-only `BOSS_COORDINATOR_MODEL` must fall back to
    /// the default rather than producing an empty/blank model slug that
    /// would fail at pane spawn with no useful diagnostic.
    #[test]
    fn coordinator_model_ignores_blank_or_whitespace_env_value() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path_str = tempdir.path().join("state.db");

        for blank in ["", "   "] {
            let blank_owned = blank.to_owned();
            let config = WorkConfig::load_from(|k| match k {
                "BOSS_COORDINATOR_MODEL" => Some(OsString::from(&blank_owned)),
                "BOSS_DB_PATH" => Some(OsString::from(&db_path_str)),
                _ => None,
            })
            .expect("config loads");
            assert_eq!(
                config.coordinator_model, DEFAULT_COORDINATOR_MODEL,
                "blank env value {blank:?} must fall back to the default"
            );
            assert_eq!(config.coordinator_model_env_override, None);
        }
    }

    #[test]
    fn tmux_socket_path_beside_db_errors_for_a_parentless_db_path() {
        let error = tmux_socket_path_beside_db(Path::new(":memory:")).unwrap_err();
        assert!(
            error.to_string().contains("no usable parent directory"),
            "error was: {error:#}"
        );
    }

    #[test]
    fn tmux_socket_path_beside_db_resolves_next_to_the_db_file() {
        let socket = tmux_socket_path_beside_db(Path::new("/tmp/x/state.db")).unwrap();
        assert_eq!(socket, Path::new("/tmp/x/tmux.sock"));
    }

    #[test]
    fn work_config_hub_is_inert_by_default_and_loads_from_env() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path().join("state.db");
        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            _ => None,
        })
        .unwrap();
        assert!(config.hub.listener_plan().unwrap().is_none());

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            crate::hub::LISTEN_ENV => Some(OsString::from("127.0.0.1:8443")),
            crate::hub::CREDENTIALS_DIR_ENV => Some(OsString::from("/tmp/hub-credentials")),
            crate::hub::TLS_CERT_ENV => Some(OsString::from("/tmp/hub.crt")),
            crate::hub::TLS_KEY_ENV => Some(OsString::from("/tmp/hub.key")),
            _ => None,
        })
        .unwrap();
        let plan = config.hub.listener_plan().unwrap().unwrap();
        assert_eq!(plan.listen, "127.0.0.1:8443".parse().unwrap());
    }

    fn progression_with(
        vars: &[(&str, &str)],
    ) -> anyhow::Result<boss_engine_storage_values::progression::ProgressionSettings> {
        let vars: Vec<(String, String)> = vars.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        super::load_progression_settings(&|name: &str| {
            vars.iter().find(|(k, _)| k == name).map(|(_, v)| OsString::from(v))
        })
    }

    #[test]
    fn progression_settings_default_to_the_placeholders_and_accept_each_override() {
        use boss_engine_storage_values::progression::ProgressionSettings;
        assert_eq!(progression_with(&[]).unwrap(), ProgressionSettings::default());

        let settings = progression_with(&[
            ("BOSS_PROGRESSION_POOL_SIZE", "2"),
            ("BOSS_PROGRESSION_SWEEP_INTERVAL_SECS", "11"),
            ("BOSS_PROGRESSION_STUCK_AFTER_SECS", "22"),
            ("BOSS_PROGRESSION_COOLDOWN_SECS", "33"),
            ("BOSS_PROGRESSION_MAX_CREATES_PER_ITEM_WINDOW", "4"),
            ("BOSS_PROGRESSION_MAX_CREATES_WINDOW_SECS", "55"),
            ("BOSS_PROGRESSION_RUN_TIMEOUT_SECS", "66"),
        ])
        .unwrap();
        assert_eq!(settings.pool_size, 2);
        assert_eq!(settings.sweep_interval_secs, 11);
        assert_eq!(settings.stuck_after_secs, 22);
        assert_eq!(settings.cooldown_secs, 33);
        assert_eq!(settings.max_creates_per_item_window, 4);
        assert_eq!(settings.max_creates_window_secs, 55);
        assert_eq!(settings.run_timeout_secs, 66);
    }

    #[test]
    fn progression_records_explicit_defaults_and_question_alarm_zero() {
        let settings = progression_with(&[
            ("BOSS_PROGRESSION_POOL_SIZE", "1"),
            ("BOSS_PROGRESSION_REMIND_AFTER_SECS", "259200"),
            ("BOSS_PROGRESSION_EXPECTED_QUESTIONS_PER_WEEK", "0"),
        ])
        .unwrap();
        assert_eq!(settings.explicit_overrides, 1 | (1 << 6) | (1 << 7));
        assert_eq!(settings.expected_questions_per_week, Some(0));
        assert_eq!(settings.remind_after_secs, 259200);
    }

    #[test]
    fn progression_settings_reject_zero_unparsable_and_out_of_range_values() {
        for name in [
            "BOSS_PROGRESSION_POOL_SIZE",
            "BOSS_PROGRESSION_SWEEP_INTERVAL_SECS",
            "BOSS_PROGRESSION_STUCK_AFTER_SECS",
            "BOSS_PROGRESSION_COOLDOWN_SECS",
            "BOSS_PROGRESSION_MAX_CREATES_PER_ITEM_WINDOW",
            "BOSS_PROGRESSION_MAX_CREATES_WINDOW_SECS",
            "BOSS_PROGRESSION_RUN_TIMEOUT_SECS",
        ] {
            let zero = progression_with(&[(name, "0")]).unwrap_err().to_string();
            assert!(zero.contains(name) && zero.contains("greater than zero"), "{zero}");
            let junk = progression_with(&[(name, "soon")]).unwrap_err().to_string();
            assert!(junk.contains(name), "{junk}");
        }
        let too_big = progression_with(&[("BOSS_PROGRESSION_MAX_CREATES_PER_ITEM_WINDOW", "4294967296")])
            .unwrap_err()
            .to_string();
        assert!(
            too_big.contains("BOSS_PROGRESSION_MAX_CREATES_PER_ITEM_WINDOW"),
            "{too_big}"
        );
        let huge_secs = progression_with(&[("BOSS_PROGRESSION_COOLDOWN_SECS", "18446744073709551615")])
            .unwrap_err()
            .to_string();
        assert!(huge_secs.contains("BOSS_PROGRESSION_COOLDOWN_SECS"), "{huge_secs}");
    }

    #[test]
    fn coordinator_acp_adapter_cmd_defaults_to_none_and_parses_shell_quoted_command() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path().join("state.db");

        let config = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            _ => None,
        })
        .unwrap();
        assert_eq!(config.coordinator_acp_adapter_cmd, None);

        let blank = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            super::COORDINATOR_ACP_ADAPTER_CMD_ENV => Some(OsString::from("   ")),
            _ => None,
        })
        .unwrap();
        assert_eq!(blank.coordinator_acp_adapter_cmd, None);

        let parsed = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            super::COORDINATOR_ACP_ADAPTER_CMD_ENV => {
                Some(OsString::from("node '/opt/acp adapter/index.js' --verbose"))
            }
            _ => None,
        })
        .unwrap();
        assert_eq!(
            parsed.coordinator_acp_adapter_cmd,
            Some(vec![
                "node".to_owned(),
                "/opt/acp adapter/index.js".to_owned(),
                "--verbose".to_owned(),
            ])
        );

        let err = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            super::COORDINATOR_ACP_ADAPTER_CMD_ENV => Some(OsString::from("node 'unclosed")),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains(super::COORDINATOR_ACP_ADAPTER_CMD_ENV));
    }

    #[test]
    fn reaper_modes_parse_separate_controls_and_reject_unknown_values() {
        let tempdir = tempfile::tempdir().unwrap();
        let db_path = tempdir.path().join("state.db");
        let default_cfg = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            _ => None,
        })
        .unwrap();
        assert_eq!(default_cfg.orphan_process_reaper_mode, None);
        assert_eq!(default_cfg.orphan_scratch_tree_sweep_mode, None);
        assert_eq!(super::ReaperMode::from_flags(true, false), super::ReaperMode::LogOnly);
        assert_eq!(super::ReaperMode::from_flags(true, true), super::ReaperMode::Enforce);
        assert_eq!(super::ReaperMode::from_flags(false, true), super::ReaperMode::Off);

        let split = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            super::ORPHAN_PROCESS_REAPER_MODE_ENV => Some(OsString::from("enforce")),
            super::ORPHAN_SCRATCH_TREE_SWEEP_MODE_ENV => Some(OsString::from("log-only")),
            _ => None,
        })
        .unwrap();
        assert_eq!(split.orphan_process_reaper_mode, Some(super::ReaperMode::Enforce));
        assert_eq!(split.orphan_scratch_tree_sweep_mode, Some(super::ReaperMode::LogOnly));

        let err = WorkConfig::load_from(|k| match k {
            "BOSS_DB_PATH" => Some(OsString::from(&db_path)),
            super::ORPHAN_PROCESS_REAPER_MODE_ENV => Some(OsString::from("yolo")),
            _ => None,
        })
        .unwrap_err();
        assert!(err.to_string().contains(super::ORPHAN_PROCESS_REAPER_MODE_ENV));
    }
}
