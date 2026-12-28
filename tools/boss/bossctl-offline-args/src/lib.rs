//! Shared command-line definitions for bossctl and its offline helper.

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Args, Debug)]
pub struct GlobalArgs {
    /// Override the engine socket path (defaults to `BOSS_SOCKET_PATH`
    /// or the engine's standard path).
    #[arg(long, global = true)]
    pub socket_path: Option<String>,

    /// Emit machine-readable JSON output where supported.
    #[arg(long, global = true)]
    pub json: bool,

    /// Fail immediately when the engine is unreachable instead of retrying
    /// with exponential backoff (default: retry for up to 10 minutes,
    /// printing progress to stderr). Equivalent to
    /// `BOSS_ENGINE_MAX_WAIT_SECS=0`.
    #[arg(long, global = true, conflicts_with = "engine_max_wait")]
    pub no_retry: bool,

    /// Maximum seconds to keep retrying an unreachable engine before
    /// failing (default 600). Overrides `BOSS_ENGINE_MAX_WAIT_SECS`.
    #[arg(long, global = true, value_name = "SECONDS")]
    pub engine_max_wait: Option<u64>,
}

#[derive(Args, Debug)]
pub struct LogsArgs {
    /// Which log / diagnostic stream to read.
    #[arg(value_enum, default_value_t = LogSource::Engine)]
    pub source: LogSource,
    /// Print the last N matching lines (default 50). `0` means unlimited.
    #[arg(short = 'n', long = "tail", default_value_t = 50)]
    pub tail: usize,
    /// Stream appended lines live, like `tail -f`. Polls every 250 ms;
    /// press Ctrl-C to stop. Initial output still honours `--tail` and
    /// filters; the live stream keeps field/grep filters but ignores
    /// `--since`/`--until`.
    #[arg(short = 'f', long)]
    pub follow: bool,
    /// Raw case-sensitive substring match on the whole line. Prefer
    /// `--target` / `--level` / `--field` / `--execution-id` for
    /// structured JSONL — substring grep false-positives on message
    /// bodies (e.g. a module name appearing in an unrelated event).
    #[arg(long)]
    pub grep: Option<String>,
    /// Only records at or after this time. Accepts relative offsets
    /// (`30m`, `6h`, `2d`, `90s`), RFC3339 (`2026-07-26T06:20:00Z`),
    /// a date (`2026-07-26` = start of that UTC day), or an epoch integer
    /// (seconds or ms).
    #[arg(long)]
    pub since: Option<String>,
    /// Only records at or before this time. Same formats as `--since`.
    /// A bare date (`2026-07-26`) is end-of-day UTC so that whole calendar
    /// day is included (exclusive next midnight).
    #[arg(long)]
    pub until: Option<String>,
    /// Match the JSON `target` field (tracing module path). Exact match
    /// or module-prefix (`boss_engine_app::app` matches
    /// `boss_engine_app::app::server`). Does **not** search message bodies.
    #[arg(long)]
    pub target: Option<String>,
    /// Match the JSON `level` field case-insensitively (`info`, `ERROR`).
    #[arg(long)]
    pub level: Option<String>,
    /// Match a structured field `key=value` (repeatable). Checks the
    /// top-level key, then a nested `fields` object. All `--field`
    /// constraints are ANDed.
    #[arg(long = "field", value_name = "KEY=VALUE")]
    pub fields: Vec<String>,
    /// Match `execution_id` or `run_id` (top-level or under `fields`).
    /// Convenience for the common "what happened to this execution?"
    /// query across trace / dispatch / spawn sources.
    #[arg(long)]
    pub execution_id: Option<String>,
    /// Override the Boss state root (defaults to
    /// `$HOME/Library/Application Support/Boss`).
    #[arg(long)]
    pub state_root: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct TailArgs {
    /// Override the Boss state root (defaults to
    /// `$HOME/Library/Application Support/Boss`).
    #[arg(long)]
    pub state_root: Option<PathBuf>,
    /// Maximum number of events to print (most recent first).
    #[arg(short = 'n', long = "n", default_value_t = 50)]
    pub n: usize,
    /// Restrict to events matching this `stage` value (e.g.
    /// `pane_spawned`).
    #[arg(long)]
    pub stage: Option<String>,
    /// Restrict to events matching this `outcome` value (`ok`,
    /// `error`, `skipped`).
    #[arg(long)]
    pub outcome: Option<String>,
}

#[derive(Args, Debug)]
pub struct DiagnoseArgs {
    /// Execution id (`exec_…`) or work-item id (primary or short).
    #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
    pub id: String,
    /// Override the Boss state root.
    #[arg(long)]
    pub state_root: Option<PathBuf>,
    /// Skip the raw per-event timeline; print signature findings only.
    #[arg(long)]
    pub signatures_only: bool,
}

#[derive(Args, Debug)]
pub struct GhostActiveArgs {
    /// Override the Boss state root.
    #[arg(long)]
    pub state_root: Option<PathBuf>,
    /// Only include entries whose last event is older than this
    /// many seconds (matches the writer-side `stage_stalled`
    /// threshold). 0 means "list every non-terminal timeline".
    #[arg(long, default_value_t = 60)]
    pub stalled_after_secs: u64,
    /// When set, restrict the output to entries the reader
    /// considers `stalled` (last event older than
    /// `--stalled-after-secs`).
    #[arg(long)]
    pub include_stalled: bool,
}

#[derive(Args, Debug)]
pub struct StateArgs {
    /// Instead of the live engine RPC state, print recent pause/resume
    /// episodes (operator- and breaker-originated) with their full audit
    /// evidence — file-scan only over `dispatch-events/current.jsonl`,
    /// so it works even when the engine is wedged.
    #[arg(long)]
    pub history: bool,
    /// Maximum number of episodes to print (most recent first). Only
    /// meaningful with `--history`.
    #[arg(short = 'n', long = "n", default_value_t = 10)]
    pub n: usize,
    /// Override the Boss state root. Only meaningful with `--history`.
    #[arg(long)]
    pub state_root: Option<PathBuf>,
}

#[derive(Args, Debug)]
pub struct StatsArgs {
    /// Override the Boss state root.
    #[arg(long)]
    pub state_root: Option<PathBuf>,
    /// Only consider events at or after this relative duration ago
    /// (e.g. `30m`, `6h`, `2d`). Defaults to all recorded events.
    #[arg(long)]
    pub since: Option<String>,
    /// Maximum number of currently-blocked items to print.
    #[arg(long, default_value_t = 10)]
    pub top: usize,
}

#[derive(Subcommand, Debug)]
pub enum DoctorAction {
    /// Verify that the tmux required for durable worker sessions is installed,
    /// executable, and supports session environment variables.
    Tmux,
}

#[derive(Subcommand, Debug)]
pub enum EnrollmentAction {
    /// Mint the single-use enrollment token for one named host.
    ///
    /// The token is bound to that host, works once, and expires after 15
    /// minutes; minting again replaces an unused token. It is shown once. Carry
    /// it to the host by hand (see the manual host enrollment runbook); it is
    /// never needed on a command line there.
    Token {
        /// The host id to enroll: the id its spoke package was installed with.
        host_id: String,
        /// Write the token to this new owner-only file instead of printing it.
        #[arg(long)]
        token_out: Option<PathBuf>,
        /// Open a revoked host again. Without this a revoked host is refused.
        #[arg(long)]
        reauthorize: bool,
        /// The hub's host-credential directory. Defaults to $BOSS_HUB_CREDENTIALS_DIR.
        #[arg(long)]
        credentials_dir: Option<PathBuf>,
    },
    /// List the hosts the hub has authorized, with their enrollment state.
    List {
        /// The hub's host-credential directory. Defaults to $BOSS_HUB_CREDENTIALS_DIR.
        #[arg(long)]
        credentials_dir: Option<PathBuf>,
    },
    /// Revoke a host's identity.
    ///
    /// Its open stream is closed, and it cannot reconnect, renew or enroll
    /// again until `token --reauthorize` opens it. Workers already running on
    /// the host are not stopped.
    Revoke {
        host_id: String,
        /// Why the host is being revoked; recorded in the audit trail.
        #[arg(long)]
        reason: String,
        /// The hub's host-credential directory. Defaults to $BOSS_HUB_CREDENTIALS_DIR.
        #[arg(long)]
        credentials_dir: Option<PathBuf>,
    },
}

/// Which engine log or diagnostic stream `bossctl logs` should read.
#[derive(clap::ValueEnum, Debug, Clone, PartialEq)]
pub enum LogSource {
    /// `engine-trace.jsonl` — structured tracing events (primary log).
    Engine,
    /// `engine-audit.log` — lifecycle events (start, socket bind, shutdown).
    Audit,
    /// `dispatch-events/current.jsonl` — dispatch pipeline stage events.
    Dispatch,
    /// `diagnostics/spawn-YYYY-MM-DD.jsonl` — worker-spawn diagnostics.
    Spawn,
    /// App + engine population-timing day files under `diagnostics/`.
    #[value(name = "population-timing")]
    PopulationTiming,
}

impl std::fmt::Display for LogSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Engine => write!(f, "engine"),
            Self::Audit => write!(f, "audit"),
            Self::Dispatch => write!(f, "dispatch"),
            Self::Spawn => write!(f, "spawn"),
            Self::PopulationTiming => write!(f, "population-timing"),
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "bossctl", bin_name = "bossctl", version, about = "Offline Boss diagnostics")]
pub struct OfflineCli {
    #[command(flatten)]
    pub global: GlobalArgs,
    #[command(subcommand)]
    pub command: OfflineCommand,
}

/// Top-level offline verbs shared with `bossctl` via `#[command(flatten)]`.
///
/// `display_order` matches `bossctl --help`. Values are offset by four because
/// `GlobalArgs` consumes 0–3 before any subcommand is added.
#[derive(Subcommand, Debug)]
pub enum OfflineTopCommand {
    /// Run local runtime diagnostics that do not require an engine connection.
    #[command(display_order = 12)]
    Doctor {
        #[command(subcommand)]
        action: DoctorAction,
    },
    /// Enroll spoke worker hosts by hand: mint a single-use token, list the
    /// hosts the hub has authorized, and revoke one.
    ///
    /// Opens the hub's host-credential directory directly, so it works while
    /// the engine is stopped. See the manual host enrollment runbook.
    #[command(display_order = 23)]
    Enrollment {
        #[command(subcommand)]
        action: EnrollmentAction,
    },
    /// Read engine diagnostic logs. Works file-scan-only — no running engine
    /// required. Resolves log paths automatically from the Boss state root.
    ///
    /// Spans rotated and day-dated files transparently as one chronological
    /// stream. Default behaviour is still a short tail; use `--since` /
    /// field filters / a larger `--tail` (or `--tail 0` for unlimited) for
    /// incident queries. When the result is capped, a truncation notice is
    /// printed to stderr so a short answer is never mistaken for absence.
    /// Global `--json` emits original JSONL records one per line (no wrapper)
    /// so `jq` pipelines keep working; notices stay on stderr.
    ///
    /// Sources:
    /// - `engine` (default) — `engine-trace.jsonl` + rotated segments
    /// - `audit` — `engine-audit.log` (+ rotated, if any)
    /// - `dispatch` — `dispatch-events/current.jsonl`
    /// - `spawn` — `diagnostics/spawn-YYYY-MM-DD.jsonl`
    /// - `population-timing` — `diagnostics/population-timing-*.jsonl` (app)
    ///   and `diagnostics/engine-population-timing-*.jsonl` (engine)
    #[command(display_order = 34)]
    Logs(LogsArgs),
}

#[derive(Subcommand, Debug)]
pub enum OfflineCommand {
    #[command(flatten)]
    Top(OfflineTopCommand),
    /// Inspect dispatch events without an engine connection.
    ///
    /// `display_order` sits between enrollment (23) and logs (34) so the
    /// helper's `--help` listing stays Doctor, Enrollment, Dispatch, Logs.
    #[command(display_order = 24)]
    Dispatch {
        #[command(subcommand)]
        action: OfflineDispatchAction,
    },
}

/// Dispatch verbs that the offline helper can run. Flattened into
/// `bossctl`'s `DispatchAction`. `display_order` matches that listing.
#[derive(Subcommand, Debug)]
pub enum OfflineDispatchAction {
    /// Print recent dispatch events from `current.jsonl`. Filterable
    /// by stage / outcome. Defaults to the last 50 events.
    #[command(display_order = 4)]
    Tail(TailArgs),
    /// Print the dispatch timeline for one execution or work item and
    /// match known failure signatures (stall, zombie redundant_spawn,
    /// spawn_ack_timeout, lease timeout, untracked-lease storm, SlotBusy,
    /// queue-side CI, …) with evidence lines and known recovery.
    ///
    /// Accepts an execution id (`exec_…`) or a work-item id (`task_…`,
    /// friendly `T<n>` / `#n` / bare `n` / `slug/n`). Short ids resolve
    /// via the shared WorkDb choke point and hard-error when missing or
    /// ambiguous — never an empty "no dispatch events" result.
    /// File-scan over dispatch JSONL + engine-trace works when the
    /// engine is wedged (state.db still required for short-id resolve).
    /// Signature catalog:
    /// `tools/boss/docs/investigations/bossctl-doctor-failure-signatures-*.md`.
    #[command(display_order = 5)]
    Diagnose(DiagnoseArgs),
    /// List executions whose dispatch timeline started but never
    /// reached a terminal stage (`pane_spawned ok`, any error, or a
    /// post-dispatch observation such as `tmux_adopt` / `execution_finalized`),
    /// and whose bound work item is not already closed (`done` /
    /// `archived`, or a closed comment). Useful when the engine logs
    /// a successful dispatch but no worker pane ever appeared in the
    /// Doing column.
    #[command(display_order = 6)]
    GhostActive(GhostActiveArgs),
    /// Show the current dispatch-pause state (paused/running and, if paused,
    /// when it was paused).
    #[command(display_order = 9)]
    State(StateArgs),
    /// Aggregate how long ready work items wait for a worker slot,
    /// broken down by the defer reason that finally cleared
    /// (`chain_serialized`, `pool_exhausted`, ...), plus the current
    /// top blocked items with their reason and wait so far. Read-only
    /// over `dispatch-events/current.jsonl` — no engine RPC, no
    /// change to dispatch behavior.
    #[command(display_order = 10)]
    Stats(StatsArgs),
}

impl OfflineDispatchAction {
    /// True when `bossctl` should exec the offline helper for this verb.
    /// `state` is live engine RPC unless `--history`.
    pub fn is_offline(&self) -> bool {
        match self {
            Self::State(StateArgs { history, .. }) => *history,
            _ => true,
        }
    }
}

/// Parse a relative duration (e.g. `30m`, `6h`, `2d`) into a millisecond
/// count. Accepts a bare non-negative integer with a `s`/`m`/`h`/`d`
/// suffix. Shared by every flag that measures "how long ago" — today
/// `dispatch stats --since` (which subtracts the result from `now_ms` to
/// get an absolute cutoff) and `comments list
/// --older-than` (which compares it directly against an age). `flag` is
/// the caller's flag name (e.g. `"--since"`, `"--older-than"`), used only
/// to make the error message name the flag the caller actually passed.
pub fn parse_duration_ms(flag: &str, value: &str) -> Result<u128> {
    let value = value.trim();
    let (digits, unit_ms) = match value.chars().last() {
        Some('s') => (&value[..value.len() - 1], 1_000u128),
        Some('m') => (&value[..value.len() - 1], 60_000u128),
        Some('h') => (&value[..value.len() - 1], 3_600_000u128),
        Some('d') => (&value[..value.len() - 1], 86_400_000u128),
        _ => bail!("invalid {flag} `{value}`: expected a number followed by s/m/h/d, e.g. `30m`"),
    };
    let count: u128 = digits
        .parse()
        .with_context(|| format!("invalid {flag} `{value}`: expected a number followed by s/m/h/d"))?;
    Ok(count.saturating_mul(unit_ms))
}
