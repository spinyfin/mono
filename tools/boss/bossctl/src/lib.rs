//! `bossctl` — the Boss-only CLI used by the coordinator session
//! running inside the Boss libghostty pane.
//!
//! Two-CLI design (see `tools/boss/docs/designs/main.md`):
//! - `boss` is the user-facing CLI for the work taxonomy
//!   (products / projects / tasks / chores).
//! - `bossctl` is the Boss-only CLI for control verbs
//!   (agents, probe, work start/cancel aliases, workspace summary).
//!
//! Verbs that map cleanly to existing engine RPCs are wired through;
//! verbs that need engine-side surfaces we have not built yet still
//! print a structured "not_implemented" response so the Boss session
//! can call them and see which ones are pending.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use boss_engine::work::WorkDb;

use anyhow::{Context, Result, bail};
use boss_client::{BossClient, Discovery};

mod agents;
mod api_client;
mod bedrock_concurrency;
mod ci;
mod command_types;
mod comments;
mod devices;
mod dispatch_concurrency;
mod duration_fmt;
mod flags;
mod focus;
mod homes;
mod host_load;
mod hosts;
mod hosts_api;
mod live_status_display;
mod merge_clicks;
mod metrics_api;
mod openrouter_concurrency;
mod pause;
mod probe;
mod proposals;
mod retention_api;
mod review;
mod review_views;
mod selected_product;
mod stuck_report;
mod traffic_split;
mod update;
mod work_executions;
mod work_wait;
mod workspace;
use boss_protocol::{
    DispatchAdmissionEntryPoint, FrontendEvent, FrontendRequest, HostedPaneState, HostedPaneStatus, LiveWorkerState,
    MetricLiveEntry, ROSTER, RequestExecutionInput, TmuxAdoptionState, TmuxWorkerStatus, WorkExecution, WorkItem,
    WorkRun,
};
use bossctl_offline_args::{
    DiagnoseArgs, DoctorAction, EnrollmentAction, GhostActiveArgs, GlobalArgs, LogsArgs, StateArgs, StatsArgs, TailArgs,
};
use clap::{Parser, Subcommand};
use command_types::TranscriptFormat;
mod offline_exec;

#[derive(Parser, Debug)]
#[command(
    name = "bossctl",
    version,
    about = "Boss-only control CLI for the Boss V2 engine",
    long_about = "bossctl drives the Boss V2 engine on behalf of the coordinator session. \
                  Worker sessions do not have access to bossctl — its presence on PATH \
                  is part of how the engine distinguishes Boss-tier requests from worker traffic."
)]
struct Cli {
    #[command(flatten)]
    global: GlobalArgs,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Inspect and steer worker sessions.
    ///
    /// Worker references resolve against the live-worker registry and then
    /// the durable pane roster, each in run-id, slot-id, crew-name order.
    /// A bare decimal integer or crew name that misses both remains a worker
    /// resolution error; it is never reinterpreted as a work-item short id.
    Agents {
        #[command(subcommand)]
        action: AgentsAction,
    },
    /// Deliver a probe promptly, interrupting a busy worker and confirming
    /// its turn ended before submitting the text. An idle worker receives
    /// it directly. Use --no-interrupt for buffered/boundary delivery.
    ///
    /// The engine checks that the probe can actually be delivered before
    /// accepting it, and prints the boundary it committed to. If it cannot
    /// deliver at all — no live pane, or a terminal worker — this exits
    /// non-zero rather than reporting a queued probe that would never arrive.
    Probe {
        /// Worker reference: run id, slot id, or crew name (e.g.
        /// `Riker`). Crew names resolve only over currently-live
        /// slots; case-insensitive.
        agent: String,
        /// Probe text the worker will see as its next prompt.
        text: String,
        /// Jump the queue: deliver this probe before any probe already
        /// waiting for the same worker. This is priority only — it does not
        /// change *where* the probe is delivered, since the engine already
        /// picks the earliest boundary the worker's pane allows.
        #[arg(long)]
        urgent: bool,
        /// Do NOT interrupt the worker's current turn; wait for a boundary
        /// instead.
        ///
        /// Interrupting is the default: a running worker is usually probed to
        /// redirect it *now*, and the boundary a non-interrupting probe waits
        /// for may be the run's last. Use this only when the message can wait
        /// — an interrupt aborts in-flight work (a partial edit, a build).
        /// With this flag the command reports what the engine accepted (and
        /// warns if delivery may never arrive); without it, it blocks until
        /// delivery settles and reports what actually happened.
        #[arg(long)]
        no_interrupt: bool,
    },
    /// Report the delivery state of a previously accepted probe, by the
    /// `probe_id` that `bossctl probe` printed.
    ///
    /// States: `queued` (waiting for its boundary), `injected` (written,
    /// awaiting confirmation), `consumed` (the worker's CLI took it as a
    /// prompt), `buffered` (written into a mid-turn agent's composer; it
    /// submits at the end of the turn), `unconfirmed` (written but unproven;
    /// also warns on stderr), `replied` (the worker answered),
    /// `dropped` (discarded before writing), `abandoned` (the run ended
    /// before delivery), `orphaned` (written, but the worker exited or was
    /// torn down before replying), `interrupt_failed` (the engine tried to
    /// interrupt the worker's turn to deliver it, the turn never ended, and
    /// nothing was written), `undeliverable` (delivery exceeded its deadline
    /// without confirmed model receipt; text may already have reached the
    /// pane or CLI queue, so check the transcript before re-issuing). Any
    /// state the engine can report exits 0 — read `delivered` (or `state=`)
    /// and `safe_to_reissue` for the delivery judgement; a non-zero exit
    /// means the id could not be read. Probe ids live in the running engine
    /// process and are not retained across a restart.
    ProbeStatus {
        /// Probe id from `bossctl probe`, e.g. `probe-4`.
        probe_id: String,
    },
    /// Work-item dispatch aliases for symmetry with `boss`.
    Work {
        #[command(subcommand)]
        action: WorkAction,
    },
    /// Inspect cube workspaces or lease/release coordinator research workspaces.
    Workspace {
        #[command(subcommand)]
        action: workspace::WorkspaceAction,
    },
    /// Automated-review control verbs.
    Review {
        #[command(subcommand)]
        action: review::ReviewAction,
    },
    /// Read failing CI job logs and retry infrastructure-failed CI jobs.
    Ci {
        #[command(subcommand)]
        action: ci::CiAction,
    },
    /// Diagnose the live-status pipeline (engine build SHA, API key
    /// presence, per-slot trigger/outcome/transcript-path detail).
    /// Read-only; no side effects on the engine.
    LiveStatus {
        #[command(subcommand)]
        action: LiveStatusAction,
    },
    /// Run local runtime diagnostics that do not require an engine connection.
    Doctor {
        #[command(subcommand)]
        action: DoctorAction,
    },
    /// Pause one or more Boss systems in a single call. Defaults to every
    /// pausable system when no SYSTEMS are given — `bossctl pause` alone
    /// pauses everything the systems registry currently knows about, so
    /// a future pausable subsystem joins the default set automatically
    /// instead of requiring a hardcoded update here. This is a thin
    /// wrapper over the same per-system pause logic `dispatch pause` /
    /// `automation pause` already use — those verbs are unchanged and
    /// remain the way to pause exactly one system.
    Pause {
        /// Systems to pause: `dispatch`, `automation`, or `state` (prints
        /// pause status instead of pausing — equivalent to `bossctl
        /// state`; cannot be combined with other systems). Omit to pause
        /// every system.
        systems: Vec<PauseArg>,
        /// Why these systems are being paused. Applied identically to
        /// every system this call pauses — one reason per invocation, not
        /// per system. Required to actually pause (fails with a
        /// non-zero exit if omitted); not needed when the only argument
        /// is `state`, since that verb only prints status.
        #[arg(long)]
        reason: Option<String>,
        /// Dispatch only: hold every spawn, PR reviews and review guides
        /// included, except explicit `bossctl agents launch` overrides. Rejected
        /// when dispatch is not among the systems being paused.
        #[arg(long)]
        all_spawns: bool,
    },
    /// Resume one or more Boss systems in a single call. Defaults to
    /// every pausable system when no SYSTEMS are given. Symmetric with
    /// `pause` — see its help for the systems registry and the
    /// relationship to `dispatch resume` / `automation resume`.
    Resume {
        /// Systems to resume. Omit to resume every system.
        systems: Vec<PauseSystem>,
    },
    /// Show pause status for every system (dispatch, automation, ...) in
    /// one view, including `paused_since` for whichever are paused, plus
    /// any active pre-start spawn-failure streak alert (a driver and worker
    /// kind whose spawns keep failing, with the count and latest error).
    /// Equivalent to `bossctl pause state`.
    State,
    /// Inspect live engine-known operational conditions (quota, spawn streaks, CI infra failures, host disk).
    Conditions,
    /// Inspect the dispatch-pipeline event stream (file-scan only —
    /// works when the engine is wedged), and pause/resume/inspect
    /// dispatch specifically via its `pause`/`resume`/`state` subcommands
    /// (see top-level `bossctl pause`/`resume`/`state` to act on every
    /// system at once instead of dispatch alone).
    Dispatch {
        #[command(subcommand)]
        action: DispatchAction,
    },
    /// Pause, resume, and inspect automation-originated activity —
    /// independent of `dispatch pause`/`resume`/`state`. See
    /// [`AutomationAction`] for the exact scope each verb holds.
    Automation {
        #[command(subcommand)]
        action: AutomationAction,
    },
    /// Query and manage engine counter / gauge metrics.
    ///
    /// Every subcommand goes through the running engine's client API
    /// (falling back to `state.db` only when the engine reports that
    /// its `client_operator_api` switch is off). `list`, `show`,
    /// `github`, and `host` return stored data (counter/gauge values
    /// may be up to 30s stale due to the flush window); `show --live`
    /// reads in-memory atomics directly, and `reset` clears both the
    /// in-memory atomic and the database row in lockstep.
    Metrics {
        #[command(subcommand)]
        action: MetricsAction,
    },
    /// List and change engine feature flags, including token-experiment
    /// splits, through the same engine store the app's Feature Flags pane
    /// uses.
    Flags {
        #[command(subcommand)]
        action: flags::FlagsAction,
    },
    /// Set up the engine's Tailscale listener and pair, list and revoke the
    /// devices that connect to it.
    Devices {
        #[command(subcommand)]
        action: devices::DevicesAction,
    },
    /// Register and manage remote SSH hosts in the Boss host registry.
    ///
    /// All subcommands read or write `state.db` directly — they work
    /// even when the engine is not running. The `local` host is
    /// auto-registered at engine first start with capabilities
    /// discovered from the local machine; a remote host discovers its
    /// capabilities over SSH when `hosts add` provisions it.
    Hosts {
        #[command(subcommand)]
        action: hosts::HostsAction,
    },
    /// Enroll spoke worker hosts by hand: mint a single-use token, list the
    /// hosts the hub has authorized, and revoke one.
    ///
    /// Opens the hub's host-credential directory directly, so it works while
    /// the engine is stopped. See the manual host enrollment runbook.
    Enrollment {
        #[command(subcommand)]
        action: EnrollmentAction,
    },
    /// Cancel never-started executions, or prune terminal ones (retention).
    ///
    /// `cancel` talks to the running engine and marks `queued` /
    /// `ready` / `waiting_dependency` rows `cancelled` so dispatch will
    /// not spawn workers for moot work. `prune` runs retention cleanup
    /// of already-terminal rows through the running engine's client API
    /// (falling back to `state.db` only when the engine reports that
    /// its `client_operator_api` or `operator_retention_pass` switch is
    /// off).
    Executions {
        #[command(subcommand)]
        action: ExecutionsAction,
    },
    /// Reclaim Boss-owned per-run Codex homes past retention policy.
    ///
    /// Operates only on roots recorded in
    /// `work_executions.driver_runtime_state` — never scans `~/.codex` or
    /// deletes a rollout because its cwd is under a cube workspace. Live
    /// (non-terminal) executions are never touched. A running engine already
    /// runs this on a background sweep (`home_retention_sweep`); this
    /// verb runs it on demand through the running engine's client API.
    CodexHomes {
        #[command(subcommand)]
        action: homes::HomesAction,
    },
    /// Reclaim Boss-owned per-run Grok home containers past retention
    /// policy. Mirrors `codex-homes` — see that verb's doc for the shared
    /// shape (only recorded roots are candidates, live executions are
    /// never touched, a running engine already sweeps on its own
    /// schedule and this verb runs it on demand through the running
    /// engine's client API).
    ///
    /// A Grok "home" is a run **container** holding both `grok-home/`
    /// (`GROK_HOME`) and `process-home/` (the scoped worker `HOME`); a
    /// reclaim removes the whole container. The credential symlink under
    /// `grok-home/auth.json` is removed as a directory entry, never
    /// followed to its target.
    GrokHomes {
        #[command(subcommand)]
        action: homes::HomesAction,
    },
    /// Reclaim Boss-owned per-run Antigravity (`agy`) home containers past
    /// retention policy. Mirrors `grok-homes` — see that verb's doc for the
    /// shared shape (only recorded roots are candidates, live executions
    /// are never touched, a running engine already sweeps on its own
    /// schedule and this verb runs it on demand through the running
    /// engine's client API).
    ///
    /// An `agy` "home" is a run **container** holding `process-home/` (the
    /// scoped worker `HOME`, with a SQLite conversation DB and a `brain/`
    /// tree), `control/`, and `rules-root/`; a reclaim removes the whole
    /// container. The login-keychain symlink under
    /// `process-home/Library/Keychains/login.keychain-db` is removed as a
    /// directory entry, never followed to its target.
    AgyHomes {
        #[command(subcommand)]
        action: homes::HomesAction,
    },
    /// Inspect and reclaim stored screenshot evidence (`boss attach`).
    ///
    /// `list` reads stored evidence through the engine's client API (falling
    /// back to `state.db` only when `client_operator_api` is disabled). `sweep`
    /// is on-demand retention: age window plus a total-bytes backstop,
    /// mirroring `codex-homes`/`grok-homes`. A running engine already sweeps on
    /// its own schedule; this verb runs it on demand through the running
    /// engine's client API.
    ///
    /// Reclaiming deletes the image bytes and leaves the row as a tombstone,
    /// so an evidence link in an already-merged PR body explains itself
    /// rather than 404ing. Blobs shared by several rows (identical renders
    /// are stored once) survive until the last row referencing them is
    /// reclaimed.
    Attachments {
        #[command(subcommand)]
        action: AttachmentsAction,
    },
    /// Read-only inspection of `work_comments` and `answer_agent_runs` rows.
    ///
    /// Asks the engine over its API, so it needs an engine that answers.
    /// While the `client_operator_api` flag is off it reads `state.db`
    /// directly. Exists so diagnosing a stuck comment thread or a missing
    /// answer-agent reply doesn't require raw `sqlite3` against `state.db`.
    Comments {
        #[command(subcommand)]
        action: comments::CommentsAction,
    },
    /// Print the product the Boss UI's product chooser is currently set
    /// to — the product a short ID (`T<n>`) should be resolved against,
    /// and the value to pass to `boss --product`.
    ///
    /// Read-only in both directions: it does not change the selection and
    /// cannot be used to drive the UI. It also never guesses. When the
    /// answer is unavailable this exits non-zero and says which case it
    /// hit — the app is not connected, nothing is selected, or the
    /// selected product no longer exists — instead of falling back to a
    /// default or first product. That fallback is the bug this verb
    /// exists to remove: short IDs are scoped per product, so resolving
    /// one against the wrong product succeeds and returns a real row for
    /// the wrong work item.
    ///
    /// `--json` emits `{"status": ...}` — `selected` (with `product_id`,
    /// `name`, `slug`, `reported_at`), `app_not_connected`,
    /// `no_selection`, or `product_unknown` — so a caller can branch on
    /// the case rather than parse a message.
    SelectedProduct,
    /// Scroll the kanban in the macOS app to a work item's card and
    /// play a short transient highlight. Accepts a short id (`T<n>`)
    /// or a canonical id. Returns an error when the app is not
    /// running, the item is deleted, or the id is unknown.
    Reveal {
        /// Work item to reveal: short id (`T<n>`) or canonical id.
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        id: String,
    },
    /// Open a markdown file in the Boss UI, the same as using the app's
    /// File ▸ Open. Relative paths are resolved against this process's
    /// current directory before being sent to the engine — the engine
    /// and the app run with different working directories, so a bare
    /// relative path would be ambiguous by the time it reached either
    /// of them. Re-opening a path that already has a window open
    /// focuses that window instead of opening a duplicate. Returns a
    /// non-zero exit with an actionable message when the Boss app is
    /// not running (no app session registered) — this verb never
    /// silently no-ops.
    Open {
        /// Path to the markdown file to open. May be relative to the
        /// current directory or absolute.
        path: String,
    },
    /// Check, download, verify, install, and restart Boss to the latest
    /// release. Works unattended even when a sheet is open or the screen
    /// is locked. Exit 0 only after the new app has registered with the
    /// replacement engine at the target version. `--check` reports the
    /// current and available versions without downloading.
    Update {
        /// Report current and available versions without downloading or
        /// installing.
        #[arg(long)]
        check: bool,
    },
    /// Merge click history: every press of a Merge control in the macOS app
    /// (including presses on disabled controls and keyboard/accessibility
    /// activations), with confirmation, local drops, send, reply and linked
    /// request ids, next to the merge requests the engine received. Click
    /// totals and engine request totals are reported separately; coverage
    /// gaps, inferred legacy IPC entries and truncation are called out.
    #[command(name = "merge-clicks")]
    MergeClicks {
        #[command(flatten)]
        args: merge_clicks::MergeClicksArgs,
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
    Logs(LogsArgs),
}

#[derive(Subcommand, Debug)]
enum LiveStatusAction {
    /// One-shot snapshot of the live-status pipeline.
    Debug,
}

#[derive(Subcommand, Debug)]
enum DispatchAction {
    /// Show or set the nine-way driver traffic split. 0% is off for allocated work.
    /// The `openrouter` (DeepSeek V4.1 Flash) share applies among small coding
    /// tasks and small revisions of implementation tasks only (standard
    /// reasoning, trivial or small effort, excluding CI fixes and conflict
    /// repairs).
    /// The `openrouter-ergo` (Amazon Ergo 1.0) share takes the same work Bedrock
    /// is allowed.
    TrafficSplit {
        /// Set the nine-way split, e.g. `--set grok=10,claude=60,codex=30,agy=0,agy-3p=0`.
        #[arg(long, value_name = "DRIVER=PCT,...", conflicts_with_all = ["grok", "claude", "codex", "agy", "agy_3p", "kiro", "bedrock", "openrouter", "openrouter_ergo"])]
        set: Option<String>,
        /// Set the Grok share percentage (omitted drivers default to 0).
        #[arg(long)]
        grok: Option<u8>,
        /// Set the Claude share percentage (omitted drivers default to 0).
        #[arg(long)]
        claude: Option<u8>,
        /// Set the Codex share percentage (omitted drivers default to 0).
        #[arg(long)]
        codex: Option<u8>,
        /// Set the Antigravity Gemini share percentage (omitted drivers default to 0).
        #[arg(long)]
        agy: Option<u8>,
        #[arg(long = "agy-3p", help = format!("Set the {} share percentage (omitted drivers default to 0).", boss_protocol::DRIVER_LABEL_AGY_3P))]
        agy_3p: Option<u8>,
        /// Set the Kiro share percentage (omitted drivers default to 0).
        #[arg(long)]
        kiro: Option<u8>,
        /// Set the Bedrock share percentage (omitted drivers default to 0).
        #[arg(long)]
        bedrock: Option<u8>,
        /// Set the OpenRouter DeepSeek V4.1 Flash share percentage, of small coding tasks and small revisions only (omitted drivers default to 0).
        #[arg(long)]
        openrouter: Option<u8>,
        /// Set the OpenRouter Amazon Ergo 1.0 share percentage, taking the same work Bedrock is allowed (omitted drivers default to 0).
        #[arg(long = "openrouter-ergo")]
        openrouter_ergo: Option<u8>,
        /// Set one driver's level (`off`, `a_little`, `normal`, `a_lot`), e.g. `--level grok=a_lot`.
        #[arg(long, value_name = "DRIVER=LEVEL", conflicts_with_all = ["set", "grok", "claude", "codex", "agy", "agy_3p", "kiro", "bedrock", "openrouter", "openrouter_ergo"])]
        level: Option<String>,
    },
    /// Show or override per-driver short-window concurrency pacing caps.
    Pacing {
        #[command(flatten)]
        args: traffic_split::PacingArgs,
    },
    /// Show or set the monthly Bedrock dollar limit (whole US dollars; 0 blocks all new launches).
    BedrockBudget {
        /// Set the monthly limit in whole US dollars (`0` stops all new Bedrock launches; no unlimited value).
        #[arg(long, value_name = "USD")]
        set: Option<u32>,
    },
    OpenrouterBudget {
        #[arg(long, value_name = "USD")]
        set: Option<u32>,
    },
    /// Items without live work, grouped by the reason they are waiting.
    Stuck {
        /// Only include items that entered their current stuck or parked state
        /// (or last changed state) at or after this time, and scope question
        /// counts to the same window. Accepts relative durations (30m/6h/2d/7d),
        /// RFC3339, YYYY-MM-DD, or Unix epoch.
        #[arg(long)]
        since: Option<String>,
        /// Only include items that have been in their current stuck or parked
        /// state for at least this duration (e.g. 0s, 1h, 7d). Defaults to 7d
        /// when neither `--since` nor `--min-age` is given (0s when `--since` is
        /// set).
        #[arg(long = "min-age")]
        min_age: Option<String>,
    },
    /// Print recent dispatch events from `current.jsonl`. Filterable
    /// by stage / outcome. Defaults to the last 50 events.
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
    Diagnose(DiagnoseArgs),
    /// List executions whose dispatch timeline started but never
    /// reached a terminal stage (`pane_spawned ok`, any error, or a
    /// post-dispatch observation such as `tmux_adopt` / `execution_finalized`),
    /// and whose bound work item is not already closed (`done` /
    /// `archived`, or a closed comment). Useful when the engine logs
    /// a successful dispatch but no worker pane ever appeared in the
    /// Doing column.
    GhostActive(GhostActiveArgs),
    /// Pause global dispatch. The engine stops dispatching new executions
    /// from all sources (auto-dispatch, reconciliation, dependency-gate-clear,
    /// manual start). Already-running executions are not interrupted. The
    /// paused state persists across engine restarts. Idempotent — pausing
    /// while already paused is a no-op.
    ///
    /// Independent of `bossctl automation pause`/`resume`: this already
    /// holds automation-pool executions from claiming a slot (they are not
    /// exempt, same as main-pool rows) but does NOT stop the automation
    /// scheduler from creating new triage passes or a running triage worker
    /// from recording a produced task — those keep queueing and drain once
    /// dispatch resumes. It never sets, clears, or implies `automation
    /// pause`/`resume`.
    ///
    /// Equivalent to `bossctl pause dispatch`. To also stop automation
    /// (the scope operators usually want), use `bossctl pause` (defaults
    /// to every system) or `bossctl pause dispatch automation`.
    Pause {
        /// Why dispatch is being paused. Required — a pause with no
        /// stated reason is worse than no reason field at all, since a
        /// reader downstream cannot tell a fabricated value from a real
        /// one.
        #[arg(long)]
        reason: String,
        /// Hold every spawn, PR reviews and review guides included. By
        /// default a dispatch pause holds new work only and lets PR
        /// reviews and review guides keep dispatching (a review is the
        /// lifecycle of a change already in flight). Use this when the
        /// spawn path itself is suspect, so a review would only burn an
        /// attempt against it. The scope is persisted with the pause and
        /// survives an engine restart. Like every operator pause it is
        /// manual-resume-only: no breaker recovery probe is admitted. Explicit
        /// `bossctl agents launch` overrides remain available.
        #[arg(long)]
        all_spawns: bool,
    },
    /// Resume global dispatch. The engine immediately drains any executions
    /// that queued while paused and resumes normal dispatch. Idempotent —
    /// resuming while already running is a no-op. Does not affect the
    /// independent automation-pause flag — see `Pause` above.
    Resume,
    /// Show the current dispatch-pause state (paused/running and, if paused,
    /// when it was paused).
    State(StateArgs),
    /// Aggregate how long ready work items wait for a worker slot,
    /// broken down by the defer reason that finally cleared
    /// (`chain_serialized`, `pool_exhausted`, ...), plus the current
    /// top blocked items with their reason and wait so far. Read-only
    /// over `dispatch-events/current.jsonl` — no engine RPC, no
    /// change to dispatch behavior.
    Stats(StatsArgs),
    /// Restrict automatic dispatch to chosen projects and products ("focus
    /// mode"). While the focus set is non-empty, only rows in a focused
    /// project or product — plus the revisions and followups the engine
    /// mints for them (review, CI-fix, merge-conflict, post-merge review) —
    /// dispatch automatically; everything else stays queued with the
    /// `focus_mode` hold reason and dispatches normally once focus is cleared
    /// or its project/product is added. Nothing is rewritten: it is only an
    /// admission gate. The global pause still overrides it, `bossctl agents
    /// launch` still bypasses it, and the concurrency cap still applies.
    /// An explicit launch also admits that item's engine-minted revisions
    /// and followups through focus for the item's lifetime, including review,
    /// CI-fix, merge-conflict and post-merge review. This launch intent and
    /// the focus set persist across engine restarts.
    Focus {
        #[command(subcommand)]
        action: focus::FocusAction,
    },
    /// Get or set the interactive-pool concurrency cap — the ceiling
    /// `drain_ready_queue` enforces on live interactive-pool workers
    /// separately from the underlying 32-slot interactive pool (legacy
    /// slots 1–16 and 45–60, main workers 1–32). Raising it lets dispatch
    /// use more of those 32 slots instead of holding rows once 8 are live;
    /// lowering it takes effect on the very next drain pass. Persisted to
    /// `state.db`, so a change survives an engine restart. Does not affect
    /// the review pool (slots 25–40), which always dispatches from its own
    /// pool. With no `--set`, prints the current cap.
    Concurrency {
        /// Set the cap to this value instead of just printing it. Must be
        /// at least 1; values above the 32-slot worker-pool ceiling are
        /// clamped down to it. Raising the cap immediately kicks the
        /// scheduler so newly-available capacity is used right away.
        #[arg(long)]
        set: Option<usize>,
    },
    /// Get or set the largest number of concurrent Bedrock workers. A
    /// maximum, not the live limit: the live limit starts at 1 and steps up
    /// only after sustained unthrottled use. Lowering it stops no running
    /// worker. With no `--set`, prints the maximum and the live state.
    BedrockConcurrency {
        /// Set the maximum; the engine refuses values outside its bounds.
        #[arg(long)]
        set: Option<u32>,
    },
    /// Get or set the largest number of concurrent OpenRouter DeepSeek workers
    /// (1-8, default 1). Work over the maximum waits. Lowering it stops no
    /// running worker. With no `--set`, prints the maximum and active workers.
    OpenrouterConcurrency {
        /// Set the maximum; the engine refuses values outside its bounds.
        #[arg(long)]
        set: Option<u32>,
    },
    /// Get or set the largest number of concurrent OpenRouter Ergo workers
    /// (1-8, default 2). Unpinned work over the maximum overflows to other
    /// eligible drivers. Lowering it stops no running worker. With no `--set`,
    /// prints the maximum and active workers.
    OpenrouterErgoConcurrency {
        /// Set the maximum; the engine refuses values outside its bounds.
        #[arg(long)]
        set: Option<u32>,
    },
}

#[derive(Subcommand, Debug)]
enum AutomationAction {
    /// Pause automation-originated activity. The engine stops starting new
    /// automation triage passes (both the scheduler's own fires and `boss
    /// automation run`'s manual fire), and stops claiming worker slots for
    /// executions bound for the automation pool — both fresh triage
    /// executions and tasks a triage worker produces. Already-running
    /// automation workers are not interrupted; they finish normally,
    /// including recording whatever task their decision produces. The
    /// paused state persists across engine restarts. Idempotent — pausing
    /// while already paused is a no-op.
    ///
    /// Independent of `bossctl dispatch pause`/`resume`: a dispatch pause
    /// already holds automation-pool *spawns* but leaves the automation
    /// scheduler free to keep creating (queueing) new triage executions.
    /// This verb additionally stops those triage passes from starting in
    /// the first place — the tighter gate you want when the goal is
    /// curbing runaway automation-produced work items, not just throttling
    /// dispatch. It never sets, clears, or implies `dispatch pause`/`resume`.
    ///
    /// Equivalent to `bossctl pause automation`. To also stop dispatch,
    /// use `bossctl pause` (defaults to every system) or `bossctl pause
    /// dispatch automation`.
    Pause {
        /// Why automation is being paused. Required — see `dispatch
        /// pause`'s `--reason` doc for why omitting it is not allowed.
        #[arg(long)]
        reason: String,
    },
    /// Resume automation-originated activity. The engine immediately
    /// drains any automation-pool executions that queued while paused and
    /// resumes normal triage scheduling. Idempotent — resuming while
    /// already running is a no-op. Does not affect the independent
    /// dispatch-pause flag — see `Pause` above.
    Resume,
    /// Show the current automation-pause state (paused/running and, if
    /// paused, when it was paused).
    State,
}

/// The registry of pausable Boss systems. This is the single source of
/// truth for what `bossctl pause`/`bossctl resume` with no arguments
/// means ("every system") — it is a Rust enum rather than a hardcoded
/// pair of dispatch/automation booleans specifically so that adding a
/// variant here is the only change needed for a new subsystem (e.g. a
/// per-poller pause) to join the default "pause everything" set; nothing
/// else derives its own list.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum PauseSystem {
    /// Worker dispatch — see `bossctl dispatch pause`.
    Dispatch,
    /// Automation triage — see `bossctl automation pause`.
    Automation,
}

impl PauseSystem {
    /// Every system in the registry — the default scope of `bossctl
    /// pause`/`bossctl resume` when no SYSTEMS are given.
    fn all() -> Vec<PauseSystem> {
        <PauseSystem as clap::ValueEnum>::value_variants().to_vec()
    }
}

/// Positional value accepted by `bossctl pause`: any [`PauseSystem`],
/// plus `state` as a discoverable alias for `bossctl state`.
#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
enum PauseArg {
    Dispatch,
    Automation,
    /// Alias for `bossctl state` — show pause status instead of pausing.
    State,
}

impl PauseArg {
    fn as_system(self) -> Option<PauseSystem> {
        match self {
            PauseArg::Dispatch => Some(PauseSystem::Dispatch),
            PauseArg::Automation => Some(PauseSystem::Automation),
            PauseArg::State => None,
        }
    }
}

#[derive(Subcommand, Debug)]
enum AgentsAction {
    /// List worker sessions and their current state.
    List {
        /// Also include every pane the app hosts that isn't a plain
        /// live-tracked worker: a slot whose live registry entry is
        /// gone but durable state still corroborates a running process
        /// (the shape a worker the engine lost track of takes — crash,
        /// terminal-fail path bug, spawn-ack timeout), and true "husk"
        /// panes (no live process either). Invisible on the default
        /// view; this is what `retire-pane` targets, and what causes a
        /// `SlotBusy` dispatch rejection.
        #[arg(long)]
        all: bool,
    },
    /// Show detailed status for a single worker. Falls back to the
    /// historical run record if the reference is a run id that is no
    /// longer live.
    Status {
        /// Worker reference: run id, slot id, or crew name (e.g.
        /// `Riker`; case-insensitive). Resolved first against the
        /// live-worker registry, then against the engine's durable
        /// pane state, so a name still resolves after the engine drops
        /// its live registry entry (crash, terminal-fail path,
        /// spawn-ack timeout).
        agent: String,
    },
    /// Bring a worker pane to the front.
    Focus {
        /// Worker reference: run id, slot id, or crew name; see `agents
        /// --help` for resolution order.
        agent: String,
    },
    /// Print the exact command that attaches this terminal to a worker's
    /// durable tmux session. The command never creates a session.
    Attach {
        /// Worker reference: execution id, run id, slot id, or crew name;
        /// see `agents --help` for resolution order.
        agent: String,
    },
    /// Send a nudge, interrupting a busy interactive worker before submission.
    Send {
        /// Worker reference: run id, slot id, or crew name; see `agents
        /// --help` for resolution order.
        agent: String,
        text: String,
    },
    /// Interrupt a worker (Esc-equivalent).
    Interrupt {
        /// Worker reference: run id, slot id, or crew name; see `agents
        /// --help` for resolution order.
        agent: String,
    },
    /// Launch a worker session for a given work item without going
    /// through the coordinator's auto-dispatch path. At main-pool capacity,
    /// uses one of eight overflow slots; fails if all eight are occupied.
    /// Other pools retain their existing hard caps.
    Launch {
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item_id: String,
        #[arg(long)]
        preferred_workspace_id: Option<String>,
        /// Pin this dispatch to a registered host. Refuses if that host is
        /// unavailable; never falls back to another host.
        #[arg(long)]
        host: Option<String>,
        /// Wait for a regular slot instead of using main-pool overflow.
        /// Retries at the pool hard cap until a slot frees or --timeout expires.
        #[arg(long)]
        wait_for_slot: bool,
        /// With --wait-for-slot, give up after this many seconds.
        #[arg(long, requires = "wait_for_slot")]
        timeout: Option<u64>,
    },
    /// Stop a worker session and release its lease.
    Stop {
        /// Worker reference: run id, slot id, or crew name. Resolved in
        /// that order — run id, then numeric slot id, then crew name —
        /// first against the live-worker registry, then against the
        /// engine's durable pane state. A bare decimal integer is always
        /// tried as a slot id and never reinterpreted as a work-item
        /// short id (e.g. `T<n>`), even if resolution misses; an
        /// unresolvable reference errors in terms of workers (live/
        /// tracked slots), not work items.
        agent: String,
    },
    /// Place an explicit hold on a live worker, exempting it from the
    /// idle-park and auto-reap sweeps until released (`agents
    /// release-hold`) or the run ends. Does NOT protect the run from
    /// `agents stop`/`agents reap` — those break-glass verbs still work
    /// on a held worker. Use this to protect a worker you know is
    /// legitimately waiting on something the automated checks haven't
    /// been taught to recognize (e.g. debugging it by hand).
    Hold {
        /// Worker reference: run id, slot id, or crew name; see `agents
        /// --help` for resolution order.
        agent: String,
        /// Free-text note explaining why the worker is held. Surfaced on
        /// `agents list`/`agents status`.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Release a hold placed by `agents hold`, restoring the normal
    /// idle-park/auto-reap sweep behavior. Idempotent — releasing a
    /// worker with no hold in place succeeds as a no-op.
    ReleaseHold {
        /// Worker reference: run id, slot id, or crew name; see `agents
        /// --help` for resolution order.
        agent: String,
    },
    /// Print the transcript of a worker's conversation.
    ///
    /// Works for both live workers and terminal/completed executions.
    /// For a completed execution, pass the execution id (`exec_*`) or
    /// run id (`run_*`) — the engine resolves the transcript path from
    /// the persistent `work_runs.transcript_path` record.
    ///
    /// By default the full transcript is returned (lines=0 means all
    /// lines). Pass `--lines N` to tail only the last N lines.
    Transcript {
        /// Worker reference: run id (`run_*`), execution id (`exec_*`),
        /// slot id, or crew name. Resolved first against the
        /// live-worker registry, then against the engine's durable
        /// pane state, so a name still resolves for a worker the
        /// engine has lost live-track of. For a completed execution
        /// with no trace in either, pass the execution id shown by
        /// `bossctl agents status <exec_id>`.
        agent: String,
        /// Number of lines to return from the end of the transcript.
        /// 0 (the default) returns the entire transcript.
        #[arg(long, default_value_t = 0)]
        lines: usize,
        /// Output format for the transcript.
        /// `text` renders a plain-text summary (default), `jsonl` prints
        /// raw JSONL lines, and `markdown` converts the transcript to
        /// formatted markdown via the engine's transcript converter.
        #[arg(long, value_enum, default_value_t = TranscriptFormat::Text)]
        format: TranscriptFormat,
        /// Hide tool_use and tool_result segments, showing only user/assistant
        /// turns. Applies to `text` and `markdown` formats; has no effect on
        /// `jsonl` (which always emits raw lines).
        #[arg(long, default_value_t = false)]
        no_tools: bool,
    },
    /// Print the prompt a run was handed, as persisted at launch.
    ///
    /// Shows the launch's recorded token-experiment outcomes (applied, or
    /// drawn but not applied and why) above the prompt body. Reads only what
    /// the engine stored when the run launched; nothing is re-composed. Prompt
    /// bodies are kept for a limited time, after which only the outcomes
    /// remain. With `--json`, prints the stored record as one JSON object.
    Prompt {
        /// Worker reference: run id (`run_*`), execution id (`exec_*`),
        /// slot id, or crew name.
        agent: String,
        /// Read this launch of the execution (the `launch_id` shown in an
        /// earlier read) instead of the newest one.
        #[arg(long)]
        launch: Option<i64>,
    },
    /// Mark an execution as `orphaned` (terminal) without releasing
    /// its cube workspace lease. Used to recover from a Boss app
    /// crash where the worker pane died but the engine still treats
    /// the run as live — the engine's startup probe misses these
    /// when the cube lease is still within its TTL.
    ///
    /// Accepts a run/execution id, slot id, or crew name — resolved
    /// the same way every other `agents` verb resolves a worker
    /// reference: first against the live-worker registry, then against
    /// the engine's durable pane state, so an orphaned worker with no
    /// live registry entry still resolves by name or slot. A reference
    /// that misses both but has the shape of a run/execution id is
    /// still forwarded raw, for a pane already torn down everywhere
    /// but its own DB row.
    Reap {
        /// Worker reference: run/execution id (e.g.
        /// `exec_18ad6336fedcb190_12`), slot id, or crew name. Look up
        /// a bare id with `bossctl workspace summary` or `boss chore
        /// show`; see `agents --help` for resolution order.
        agent: String,
    },
    /// Show each worker pool's (main, automation, review) capacity,
    /// idle count, and every currently-claimed slot with its holding
    /// execution id and whether a live worker still backs it.
    ///
    /// A claim with `live=false` and a terminal `execution_status` has
    /// outlived its execution — either the periodic pool-claim
    /// reconciler hasn't gotten to it yet (claims past their grace
    /// period self-heal within ~60-120s) or the path that terminated
    /// the execution has a bug. This is the tool for diagnosing
    /// "pool reports N/M busy but `agents list` shows fewer live
    /// workers" without manually diffing `agents list` against
    /// `dispatch.jsonl` rejections.
    Pools,
    /// Break-glass: tear down a pane the engine has NO live-tracked run
    /// for — a worker pane the app still hosts that the engine has
    /// already forgotten (crash, terminal-fail path bug, spawn-ack
    /// timeout).
    ///
    /// Accepts a slot id, crew name, or run id — resolved the same way
    /// every other `agents` verb resolves a worker reference: first
    /// against the live-worker registry, then against the engine's
    /// durable pane state. A bare number is always accepted directly
    /// as a slot id with no lookup, so a slot invisible to both the
    /// live registry and the app can still be targeted by number.
    ///
    /// Refuses if the engine's own live-worker registry still shows a
    /// live (or terminal-but-contradicted-by-real-activity) run in the
    /// slot — that pane is not safe to tear down blind; use `agents
    /// stop` for it instead. When there is no live registry entry at
    /// all but durable state corroborates a still-running process for
    /// an inferred-terminal execution (the shape a worker the engine
    /// lost track of takes), this no longer refuses: it reaps the
    /// process the same way `agents stop` would, then completes the
    /// retirement. Use `agents list --all` to see every hosted pane's
    /// state before retiring one.
    RetirePane {
        /// Worker reference: slot id (1-indexed, matches the app's
        /// Workers grid numbering and `agents list --all` output),
        /// crew name, or run id.
        agent: String,
    },
}

#[derive(Subcommand, Debug)]
enum WorkAction {
    /// Preserve an orphaned predecessor and clear its stuck recovery wait.
    ClearPredecessor {
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item_id: String,
        /// Accept loss only when the predecessor workspace or working copy is gone.
        #[arg(long)]
        discard_predecessor_work: bool,
    },
    /// Request the engine schedule a work item for execution.
    Start {
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item_id: String,
        #[arg(long)]
        priority: Option<i64>,
        #[arg(long)]
        preferred_workspace_id: Option<String>,
        /// Pin this dispatch to a registered host. Refuses if that host is
        /// unavailable; never falls back to another host.
        #[arg(long)]
        host: Option<String>,
        /// Bypass an active *operator*-originated global dispatch pause for
        /// this one request. Distinct from `bossctl agents launch`'s pool
        /// growth: this never grows a worker pool, never skips the
        /// interactive concurrency cap, unmet dependencies, or any other
        /// admission constraint, and a breaker-originated pause is never
        /// overridable. Refuses outright (with no queued residue left
        /// behind) when any non-overridable constraint blocks the item —
        /// see
        /// `docs/designs/operator-forced-dispatch-while-dispatch-is-paused.md`.
        #[arg(long)]
        force: bool,
    },
    /// Block until an execution leaves its pre-run states, then print the
    /// final status with its wait reason or last error.
    ///
    /// Takes an execution id or a work item id (the item's newest
    /// execution is followed). Exit status: 0 started, 1 failed, 3 timed
    /// out, 4 lookup/connection/argument error, 5 left the selected states
    /// without starting. All pre-run states are waited on by default.
    Wait {
        /// Execution id (`exec_…`) or work item id.
        reference: String,
        /// Keep waiting while the execution is in any of these statuses.
        /// Default: every pre-run status.
        #[arg(long, value_delimiter = ',')]
        until_not: Vec<String>,
        /// Give up after this many seconds (exit status 3). Default: wait forever.
        #[arg(long)]
        timeout: Option<u64>,
    },
    /// Cancel a queued or running execution (any non-terminal status).
    ///
    /// For never-started rows only, prefer `bossctl executions cancel`,
    /// which refuses live workers (pointing at `agents stop`) and
    /// records an operator reason in the audit trail.
    Cancel { execution_id: String },
    /// Full execution history for a work item — every `work_executions`
    /// row regardless of status, oldest first, with the host each one
    /// ran on. Reads through the engine's client API (falling back to
    /// `state.db` only when `client_operator_api` is disabled).
    /// Exec ids are ready to paste into `bossctl dispatch diagnose`.
    /// Includes the item's durable reconciliation history, even for attempts
    /// whose execution rows have been removed by retention.
    Executions {
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item_id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Show the latest validated project plan for a design task.
    ProjectPlan {
        #[arg(value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        design_task_id: String,
        /// Boss state-root directory. Selects the engine whose socket is in that
        /// directory; a `--socket-path` in another directory is refused.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Inspect the `worker_proposals` ledger.
    Proposals {
        #[command(subcommand)]
        action: ProposalsAction,
    },
}

#[derive(Subcommand, Debug)]
enum ProposalsAction {
    /// List `worker_proposals` rows, newest first, optionally filtered.
    /// Shows the full ledger — including `rejected`/`expired` history —
    /// per the design's §"UI visibility and provenance": the ledger is
    /// CLI-inspectable even though it gets no app-side UI surface. Reads
    /// through the engine's client API (falling back to `state.db` only when
    /// `client_operator_api` is disabled).
    List {
        /// Restrict to proposals filed against this execution.
        #[arg(long)]
        execution_id: Option<String>,
        /// Restrict to proposals filed against this work item (across all
        /// its executions). Accepts primary id or friendly short id.
        #[arg(long, value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item_id: Option<String>,
        /// Restrict to one proposal kind (e.g. `followup_task`, `blocked`).
        #[arg(long)]
        kind: Option<String>,
        /// Restrict to one disposition (`proposed`, `applied`, `rejected`,
        /// `superseded`, `expired`).
        #[arg(long)]
        state: Option<String>,
        /// Cap the number of rows returned, newest first (default 50). `0`
        /// means unlimited.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Show the full stored record for one proposal: its payload and its
    /// disposition (state, decided-by, decision reason, applied_ref), not
    /// just the summary line `list` prints.
    Show {
        /// The proposal id (`prp_…`) — never a work-item id.
        proposal_id: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum MetricsAction {
    /// List all registered counters and gauges with current value and
    /// last-update time. Queries stored rows through the running
    /// engine's client API (falling back to `state.db` only when its
    /// `client_operator_api` switch is off). Values may be up to 30s
    /// stale due to the flush interval.
    List {
        /// Filter to metrics whose name starts with this prefix
        /// (e.g. `pr_url_capture`).
        #[arg(long)]
        prefix: Option<String>,
        /// Override the Boss state-root directory (defaults to
        /// `$HOME/Library/Application Support/Boss` or `$BOSS_DB_PATH`).
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Show one metric with its description, current value, and
    /// metadata. Queries stored rows through the running engine's
    /// client API by default (falling back to `state.db` only when its
    /// `client_operator_api` switch is off); pass `--live` to read the
    /// in-memory atomic directly (bypasses the 30s flush-staleness
    /// window).
    Show {
        /// The metric name (e.g.
        /// `pr_url_capture.primary_path.hit`).
        name: String,
        /// Read the in-memory atomic directly via engine RPC,
        /// bypassing flush-staleness. Requires a running engine.
        #[arg(long)]
        live: bool,
        /// Override the Boss state-root directory (ignored when
        /// `--live` is set).
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// GitHub API usage attributed by subsystem: calls, quota units
    /// spent, and the implied hourly rate against the 5000/hour budget.
    ///
    /// Queries the per-call `github_api_calls` rows through the running
    /// engine's client API (falling back to `state.db` only when its
    /// `client_operator_api` switch is off), which is what the
    /// `github_api.*` counters cannot answer on their own: a counter is
    /// a monotonic total, and the GitHub budget is a rate over a
    /// rolling hour.
    Github {
        /// Look back this many hours (default 24).
        #[arg(long, default_value_t = 24)]
        hours: u32,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Current host-load sample (load average, CPU, memory, swap) and the
    /// retained series over a time window. Queries the running engine's
    /// client API (falling back to `state.db` only when its
    /// `client_operator_api` switch is off). Text output is in local
    /// time; `--json` carries UTC epoch milliseconds.
    Host {
        /// Look back this far: a number plus s/m/h/d (e.g. `30m`, `6h`,
        /// `2d`).
        #[arg(long, default_value = "1h")]
        window: String,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Reset one or all metrics to zero (both in-memory and in
    /// `state.db`) via engine RPC. Counters are truly monotonic
    /// across the framework's lifetime unless reset explicitly; this
    /// is the only way to restart accumulation.
    Reset {
        /// Name of the metric to reset. Mutually exclusive with
        /// `--all`.
        name: Option<String>,
        /// Reset every registered counter and gauge to zero.
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },
}

#[derive(Subcommand, Debug)]
enum ExecutionsAction {
    /// Cancel a never-started (`queued` / `ready` / `waiting_dependency`)
    /// execution so dispatch will not spawn a worker for it.
    ///
    /// This is the verb for "this queued work is moot" — e.g. the work
    /// was finished by other means and a ready successor would only
    /// re-do it. Marks the row `cancelled` (distinct from `orphaned`,
    /// which means the engine lost a once-live run).
    ///
    /// Refuses executions that have already started. Stopping a live
    /// worker is a different operation: use `bossctl agents stop`.
    /// For any non-terminal row including running, use
    /// `bossctl work cancel`.
    ///
    /// Select either by execution id or by `--work-item` (cancels every
    /// never-started execution currently on that item). Optional
    /// `--reason` is recorded in the engine audit trail.
    Cancel {
        /// Execution id to cancel (e.g. `exec_…`). Mutually exclusive
        /// with `--work-item`.
        execution_id: Option<String>,
        /// Cancel every never-started execution for this work item
        /// (canonical id or short id as accepted by the engine).
        #[arg(long, value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item: Option<String>,
        /// Operator reason recorded in `engine-audit.log` and the
        /// terminalization log line.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Delete never-started terminal (`abandoned` / `failed` / `orphaned` /
    /// `cancelled`) `work_executions` rows past the retention bound.
    /// `completed` executions are never touched, and neither is any
    /// execution that actually started (`started_at IS NOT NULL`) — once a
    /// worker spawned, its terminal row is kept indefinitely regardless of
    /// age. Always keeps the most recent `--keep-per-work-item` eligible
    /// rows per work item regardless of age, so recent diagnostics survive.
    ///
    /// Does **not** cancel live or queued work — only deletes rows that
    /// are already terminal. Use `executions cancel` for moot ready rows.
    Prune {
        /// Only prune rows whose `created_at` is more than this many days
        /// old.
        #[arg(long, default_value_t = boss_engine_storage_values::retention_defaults::execution::DEFAULT_MAX_AGE_SECS / (24 * 60 * 60))]
        older_than_days: i64,
        /// Always keep at least this many of the most recent eligible
        /// executions per work item, regardless of age.
        #[arg(long, default_value_t = boss_engine_storage_values::retention_defaults::execution::DEFAULT_KEEP_PER_WORK_ITEM)]
        keep_per_work_item: u32,
        /// Preview what would be deleted without deleting anything.
        #[arg(long)]
        dry_run: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
enum AttachmentsAction {
    /// List stored evidence, newest first, with the run that produced each
    /// image and whether retention has reclaimed its bytes.
    List {
        /// Only show attachments for one work item.
        #[arg(long, value_name = boss_protocol::WORK_ITEM_ID_VALUE_NAME)]
        work_item: Option<String>,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
    /// Reclaim stored evidence past the retention policy, and collect blobs
    /// no row references (what a crash between the store write and the row
    /// insert leaves behind). Live executions' evidence is never touched.
    Sweep {
        /// Only reclaim attachments created more than this many days ago.
        #[arg(long, default_value_t = boss_engine_storage_values::retention_defaults::attachments::DEFAULT_MAX_AGE_DAYS)]
        older_than_days: u64,
        /// Total-bytes backstop across retained evidence: once exceeded, the
        /// oldest is reclaimed first regardless of age.
        #[arg(long, default_value_t = boss_engine_storage_values::retention_defaults::attachments::DEFAULT_MAX_TOTAL_BYTES)]
        max_total_bytes: u64,
        /// Preview what would be reclaimed without changing anything.
        #[arg(long)]
        dry_run: bool,
        /// Override the Boss state-root directory.
        #[arg(long)]
        state_root: Option<PathBuf>,
    },
}

pub fn run() -> ExitCode {
    let cli = Cli::parse();
    if offline_exec::is_offline(&cli.command) {
        return offline_exec::replace();
    }
    let _ = RETRY_OVERRIDES.set((cli.global.no_retry, cli.global.engine_max_wait));
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(err) => {
            eprintln!("bossctl: failed to start tokio runtime: {err}");
            return ExitCode::from(1);
        }
    };
    match runtime.block_on(dispatch(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("bossctl: {err:#}");
            ExitCode::from(1)
        }
    }
}

async fn dispatch(cli: Cli) -> Result<()> {
    let Cli { global: cli, command } = cli;
    match command {
        Command::Probe {
            agent,
            text,
            urgent,
            no_interrupt,
        } => probe::probe_run(&cli.socket_path, cli.json, agent, text, urgent, !no_interrupt).await,
        Command::ProbeStatus { probe_id } => probe::probe_status(&cli.socket_path, cli.json, probe_id).await,
        Command::Agents {
            action: AgentsAction::Status { agent },
        } => agents::agents_status(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action: AgentsAction::List { all },
        } => agents::agents_list_live(&cli.socket_path, cli.json, all).await,
        Command::Agents {
            action: AgentsAction::Stop { agent },
        } => agents::agents_stop(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action: AgentsAction::Hold { agent, reason },
        } => agents::agents_hold(&cli.socket_path, cli.json, agent, reason).await,
        Command::Agents {
            action: AgentsAction::ReleaseHold { agent },
        } => agents::agents_release_hold(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action: AgentsAction::Focus { agent },
        } => agents::agents_focus(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action: AgentsAction::Attach { agent },
        } => agents::agents_attach(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action: AgentsAction::Send { agent, text },
        } => agents::agents_send(&cli.socket_path, cli.json, agent, text).await,
        Command::Agents {
            action: AgentsAction::Interrupt { agent },
        } => agents::agents_interrupt(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action:
                AgentsAction::Transcript {
                    agent,
                    lines,
                    format,
                    no_tools,
                },
        } => agents::agents_transcript(&cli.socket_path, cli.json, agent, lines, format, no_tools).await,
        Command::Agents {
            action: AgentsAction::Prompt { agent, launch },
        } => agents::agents_prompt(&cli.socket_path, cli.json, agent, launch).await,
        Command::Agents {
            action: AgentsAction::Reap { agent },
        } => agents::agents_reap(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action: AgentsAction::Pools,
        } => agents::agents_pools(&cli.socket_path, cli.json).await,
        Command::Agents {
            action: AgentsAction::RetirePane { agent },
        } => agents::agents_retire_pane(&cli.socket_path, cli.json, agent).await,
        Command::Agents {
            action:
                AgentsAction::Launch {
                    work_item_id,
                    preferred_workspace_id,
                    host,
                    wait_for_slot,
                    timeout,
                },
        } => {
            agents::agents_launch(
                &cli.socket_path,
                cli.json,
                work_item_id,
                preferred_workspace_id,
                host,
                wait_for_slot.then(|| timeout.map(std::time::Duration::from_secs)),
            )
            .await
        }
        Command::Work {
            action:
                WorkAction::Wait {
                    reference,
                    until_not,
                    timeout,
                },
        } => work_wait::work_wait(&cli.socket_path, cli.json, reference, until_not, timeout).await,
        Command::Work {
            action:
                WorkAction::Start {
                    work_item_id,
                    priority,
                    preferred_workspace_id,
                    host,
                    force,
                },
        } => {
            agents::work_start(
                &cli.socket_path,
                cli.json,
                work_item_id,
                priority,
                preferred_workspace_id,
                host,
                force,
            )
            .await
        }
        Command::Work {
            action:
                WorkAction::ClearPredecessor {
                    work_item_id,
                    discard_predecessor_work,
                },
        } => agents::clear_predecessor(&cli.socket_path, cli.json, work_item_id, discard_predecessor_work).await,
        Command::Work {
            action: WorkAction::Cancel { execution_id },
        } => agents::work_cancel(&cli.socket_path, cli.json, execution_id).await,
        Command::Work {
            action: WorkAction::Executions {
                work_item_id,
                state_root,
            },
        } => work_executions::work_executions(&cli.socket_path, cli.json, state_root, &work_item_id).await,
        Command::Work {
            action: WorkAction::ProjectPlan {
                design_task_id,
                state_root,
            },
        } => proposals::work_project_plan(&cli.socket_path, cli.json, state_root, &design_task_id).await,
        Command::Work {
            action:
                WorkAction::Proposals {
                    action:
                        ProposalsAction::List {
                            execution_id,
                            work_item_id,
                            kind,
                            state,
                            limit,
                            state_root,
                        },
                },
        } => {
            proposals::work_proposals_list(
                &cli.socket_path,
                cli.json,
                state_root,
                execution_id,
                work_item_id,
                kind,
                state,
                limit,
            )
            .await
        }
        Command::Work {
            action:
                WorkAction::Proposals {
                    action:
                        ProposalsAction::Show {
                            proposal_id,
                            state_root,
                        },
                },
        } => proposals::work_proposals_show(&cli.socket_path, cli.json, state_root, &proposal_id).await,
        Command::Workspace { action } => workspace::run(&cli.socket_path, cli.json, action).await,
        Command::Review {
            action: review::ReviewAction::Start { pr_number, repo },
        } => review::review_start(&cli.socket_path, cli.json, pr_number, repo).await,
        Command::Review {
            action: review::ReviewAction::Show { work_item, state_root },
        } => review::review_show(&cli.socket_path, cli.json, state_root, work_item).await,
        Command::Review {
            action:
                review::ReviewAction::Batches {
                    work_item,
                    reports,
                    state_root,
                },
        } => review::review_batches(&cli.socket_path, cli.json, state_root, work_item, reports).await,
        Command::Review {
            action:
                review::ReviewAction::Report {
                    proposal_or_member_id,
                    state_root,
                },
        } => review::review_report(&cli.socket_path, cli.json, state_root, proposal_or_member_id).await,
        Command::Review {
            action:
                review::ReviewAction::LiveBatches {
                    limit,
                    reports,
                    state_root,
                },
        } => review::review_live_batches(&cli.socket_path, cli.json, state_root, limit, reports).await,
        Command::Review {
            action:
                review::ReviewAction::Stats {
                    product,
                    since,
                    until,
                    state_root,
                },
        } => review::review_stats(&cli.socket_path, cli.json, state_root, product, since, until).await,
        Command::Review {
            action: review::ReviewAction::Drivers { action },
        } => review::review_drivers(&cli.socket_path, cli.json, action).await,
        Command::LiveStatus {
            action: LiveStatusAction::Debug,
        } => live_status_debug(&cli.socket_path, cli.json).await,

        Command::Dispatch {
            action: DispatchAction::Stuck { since, min_age },
        } => stuck_report::run(&cli.socket_path, cli.json, since.as_deref(), min_age.as_deref()).await,
        Command::Pause {
            systems,
            reason,
            all_spawns,
        } => {
            if systems.iter().any(|s| matches!(s, PauseArg::State)) {
                if systems.len() > 1 {
                    bail!("`bossctl pause state` does not take additional systems");
                }
                pause::unified_state(&cli.socket_path, cli.json).await
            } else {
                let reason = pause::require_pause_reason(reason)?;
                let targets = pause::pause_arg_targets(&systems);
                if all_spawns && !targets.contains(&PauseSystem::Dispatch) {
                    bail!("--all-spawns applies to dispatch only, but dispatch is not among the systems being paused");
                }
                let scope = pause::dispatch_pause_scope(all_spawns);
                pause::set_paused_for_systems(&cli.socket_path, cli.json, &targets, Some(reason), scope).await
            }
        }
        Command::Resume { systems } => {
            let targets = if systems.is_empty() {
                PauseSystem::all()
            } else {
                systems
            };
            pause::set_paused_for_systems(&cli.socket_path, cli.json, &targets, None, Default::default()).await
        }
        Command::State => pause::unified_state(&cli.socket_path, cli.json).await,
        Command::Conditions => pause::run_conditions(&cli.socket_path, cli.json).await,
        Command::Dispatch {
            action: DispatchAction::Pause { reason, all_spawns },
        } => {
            pause::dispatch_set_paused(
                &cli.socket_path,
                cli.json,
                Some(reason),
                pause::dispatch_pause_scope(all_spawns),
            )
            .await
        }
        Command::Dispatch {
            action: DispatchAction::Resume,
        } => pause::dispatch_set_paused(&cli.socket_path, cli.json, None, Default::default()).await,
        Command::Dispatch {
            action: DispatchAction::State(StateArgs { history: false, .. }),
        } => pause::dispatch_state(&cli.socket_path, cli.json).await,
        Command::Dispatch {
            action: DispatchAction::Focus { action },
        } => focus::run(&cli.socket_path, cli.json, action).await,
        Command::Dispatch {
            action: DispatchAction::Concurrency { set },
        } => dispatch_concurrency::dispatch_concurrency(&cli.socket_path, cli.json, set).await,
        Command::Dispatch {
            action: DispatchAction::BedrockConcurrency { set },
        } => bedrock_concurrency::run(&cli.socket_path, cli.json, set).await,
        Command::Dispatch {
            action: DispatchAction::OpenrouterConcurrency { set },
        } => openrouter_concurrency::run(&cli.socket_path, cli.json, set).await,
        Command::Dispatch {
            action: DispatchAction::OpenrouterErgoConcurrency { set },
        } => openrouter_concurrency::run_ergo(&cli.socket_path, cli.json, set).await,
        Command::Dispatch {
            action:
                DispatchAction::TrafficSplit {
                    set,
                    grok,
                    claude,
                    codex,
                    agy,
                    agy_3p,
                    kiro,
                    bedrock,
                    openrouter,
                    openrouter_ergo,
                    level,
                },
        } => {
            traffic_split::run(
                &cli.socket_path,
                cli.json,
                traffic_split::TrafficSplitArgs::builder()
                    .maybe_set(set)
                    .maybe_grok(grok)
                    .maybe_claude(claude)
                    .maybe_codex(codex)
                    .maybe_agy(agy)
                    .maybe_agy_3p(agy_3p)
                    .maybe_kiro(kiro)
                    .maybe_bedrock(bedrock)
                    .maybe_openrouter(openrouter)
                    .maybe_openrouter_ergo(openrouter_ergo)
                    .maybe_level(level)
                    .build(),
            )
            .await
        }
        Command::Dispatch {
            action: DispatchAction::Pacing { args },
        } => traffic_split::run_pacing(&cli.socket_path, cli.json, args).await,
        Command::Dispatch {
            action: DispatchAction::BedrockBudget { set },
        } => traffic_split::run_bedrock_budget(&cli.socket_path, cli.json, set).await,
        Command::Dispatch {
            action: DispatchAction::OpenrouterBudget { set },
        } => traffic_split::run_openrouter_budget(&cli.socket_path, cli.json, set).await,
        Command::Flags { action } => flags::run(&cli.socket_path, cli.json, action).await,
        Command::Devices { action } => devices::run(&cli.socket_path, cli.json, action).await,
        Command::Ci { action } => ci::run(&cli.socket_path, cli.json, action).await,
        Command::Automation {
            action: AutomationAction::Pause { reason },
        } => pause::automation_set_paused(&cli.socket_path, cli.json, Some(reason)).await,
        Command::Automation {
            action: AutomationAction::Resume,
        } => pause::automation_set_paused(&cli.socket_path, cli.json, None).await,
        Command::Automation {
            action: AutomationAction::State,
        } => pause::automation_state(&cli.socket_path, cli.json).await,
        Command::Metrics {
            action: MetricsAction::List { prefix, state_root },
        } => metrics_list(&cli.socket_path, cli.json, state_root, prefix.as_deref()).await,
        Command::Metrics {
            action: MetricsAction::Show { name, live, state_root },
        } => metrics_show(&cli.socket_path, cli.json, state_root, &name, live).await,
        Command::Metrics {
            action: MetricsAction::Github { hours, state_root },
        } => metrics_github(&cli.socket_path, cli.json, state_root, hours).await,
        Command::Metrics {
            action: MetricsAction::Host { window, state_root },
        } => host_load::host_load(&cli.socket_path, cli.json, state_root, &window).await,
        Command::Metrics {
            action: MetricsAction::Reset { name, all },
        } => {
            let target = if all { None } else { name };
            metrics_reset(&cli.socket_path, cli.json, target).await
        }
        Command::Hosts {
            action:
                hosts::HostsAction::Add {
                    id,
                    ssh_target,
                    pool_size,
                    tags,
                    skip_wrapper_push,
                    state_root,
                },
        } => {
            hosts::hosts_add(
                &cli.socket_path,
                cli.json,
                state_root,
                boss_protocol_client_operator::v1::AddHostRequest {
                    id,
                    ssh_target,
                    pool_size,
                    tags,
                    skip_wrapper_push,
                },
            )
            .await
        }
        Command::Hosts {
            action: hosts::HostsAction::List { enabled, state_root },
        } => hosts::hosts_list(&cli.socket_path, cli.json, state_root, enabled).await,
        Command::Hosts {
            action: hosts::HostsAction::Show { id, state_root },
        } => hosts::hosts_show(&cli.socket_path, cli.json, state_root, id).await,
        Command::Hosts {
            action: hosts::HostsAction::Probe { id, state_root },
        } => hosts::hosts_probe(&cli.socket_path, cli.json, state_root, id).await,
        Command::Hosts {
            action:
                hosts::HostsAction::Tag {
                    action: hosts::HostsTagAction::Add { id, tags, state_root },
                },
        } => hosts::hosts_tag_add(&cli.socket_path, cli.json, state_root, id, tags).await,
        Command::Hosts {
            action:
                hosts::HostsAction::Tag {
                    action: hosts::HostsTagAction::Remove { id, tags, state_root },
                },
        } => hosts::hosts_tag_remove(&cli.socket_path, cli.json, state_root, id, tags).await,
        Command::Hosts {
            action: hosts::HostsAction::Enable { id, state_root },
        } => hosts::hosts_set_enabled(&cli.socket_path, cli.json, state_root, id, true).await,
        Command::Hosts {
            action: hosts::HostsAction::Disable { id, state_root },
        } => hosts::hosts_set_enabled(&cli.socket_path, cli.json, state_root, id, false).await,
        Command::Hosts {
            action: hosts::HostsAction::Remove { id, state_root },
        } => hosts::hosts_remove(&cli.socket_path, cli.json, state_root, id).await,
        Command::Executions {
            action:
                ExecutionsAction::Cancel {
                    execution_id,
                    work_item,
                    reason,
                },
        } => agents::executions_cancel(&cli.socket_path, cli.json, execution_id, work_item, reason).await,
        Command::Executions {
            action:
                ExecutionsAction::Prune {
                    older_than_days,
                    keep_per_work_item,
                    dry_run,
                    state_root,
                },
        } => {
            executions_prune(
                &cli.socket_path,
                cli.json,
                state_root,
                older_than_days,
                keep_per_work_item,
                dry_run,
            )
            .await
        }
        Command::CodexHomes {
            action:
                homes::HomesAction::Sweep {
                    older_than_days,
                    max_total_bytes,
                    dry_run,
                    state_root,
                },
        } => {
            homes::homes_sweep(
                boss_engine::driver::HARNESS_CODEX,
                &cli.socket_path,
                cli.json,
                state_root,
                older_than_days,
                max_total_bytes,
                dry_run,
            )
            .await
        }
        Command::GrokHomes {
            action:
                homes::HomesAction::Sweep {
                    older_than_days,
                    max_total_bytes,
                    dry_run,
                    state_root,
                },
        } => {
            homes::homes_sweep(
                boss_engine::driver::HARNESS_GROK,
                &cli.socket_path,
                cli.json,
                state_root,
                older_than_days,
                max_total_bytes,
                dry_run,
            )
            .await
        }
        Command::AgyHomes {
            action:
                homes::HomesAction::Sweep {
                    older_than_days,
                    max_total_bytes,
                    dry_run,
                    state_root,
                },
        } => {
            homes::homes_sweep(
                boss_engine::driver::HARNESS_AGY,
                &cli.socket_path,
                cli.json,
                state_root,
                older_than_days,
                max_total_bytes,
                dry_run,
            )
            .await
        }
        Command::Attachments {
            action: AttachmentsAction::List { work_item, state_root },
        } => attachments_list(&cli.socket_path, cli.json, state_root, work_item).await,
        Command::Attachments {
            action:
                AttachmentsAction::Sweep {
                    older_than_days,
                    max_total_bytes,
                    dry_run,
                    state_root,
                },
        } => {
            attachments_sweep(
                &cli.socket_path,
                cli.json,
                state_root,
                older_than_days,
                max_total_bytes,
                dry_run,
            )
            .await
        }
        Command::Comments {
            action:
                comments::CommentsAction::List {
                    task,
                    artifact,
                    artifact_kind,
                    include_resolved,
                    intent,
                    awaiting_answer,
                    older_than,
                    state_root,
                },
        } => {
            comments::comments_list(
                &cli.socket_path,
                cli.json,
                comments::CommentsListOptions {
                    state_root,
                    selector: comments::CommentsListSelector {
                        task,
                        artifact,
                        artifact_kind,
                    },
                    filters: comments::CommentsListFilters {
                        include_resolved,
                        intent,
                        awaiting_answer,
                        older_than,
                    },
                },
            )
            .await
        }
        Command::Comments {
            action: comments::CommentsAction::Show { comment_id, state_root },
        } => comments::comments_show(&cli.socket_path, cli.json, state_root, &comment_id).await,
        Command::Comments {
            action: comments::CommentsAction::Runs { comment_id, state_root },
        } => comments::comments_runs(&cli.socket_path, cli.json, state_root, &comment_id).await,
        Command::SelectedProduct => selected_product::selected_product(&cli.socket_path, cli.json).await,
        Command::Reveal { id } => agents::reveal_work_item(&cli.socket_path, cli.json, id).await,
        Command::MergeClicks { args } => merge_clicks::run(&cli.socket_path, cli.json, &args).await,
        Command::Open { path } => agents::open_document(&cli.socket_path, cli.json, path).await,
        Command::Update { check } => update::run(&cli.socket_path, cli.json, check).await,
        Command::Logs(_)
        | Command::Doctor { .. }
        | Command::Enrollment { .. }
        | Command::Dispatch {
            action:
                DispatchAction::Tail(_)
                | DispatchAction::Diagnose(_)
                | DispatchAction::GhostActive(_)
                | DispatchAction::Stats(_)
                | DispatchAction::State(_),
        } => {
            unreachable!("offline commands execute before the runtime starts")
        }
    }
}

fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// `--no-retry` / `--engine-max-wait`, recorded once at startup so the many
/// `connect(&cli.socket_path)` call sites need not each thread them through.
static RETRY_OVERRIDES: std::sync::OnceLock<(bool, Option<u64>)> = std::sync::OnceLock::new();

pub(crate) fn retry_overrides() -> (bool, Option<u64>) {
    RETRY_OVERRIDES.get().copied().unwrap_or_default()
}

pub(crate) async fn connect(socket_path: &Option<String>) -> Result<BossClient> {
    let (no_retry, max_wait) = retry_overrides();
    let discovery = Discovery::from_env(socket_path.as_deref())
        .context("resolving engine discovery profile")?
        .with_retry_overrides(no_retry, max_wait);
    BossClient::connect(&discovery).await.context("connecting to engine")
}

fn print_execution(json: bool, execution: &WorkExecution) {
    if json {
        println!(
            "{}",
            serde_json::to_string(execution).expect("WorkExecution serializes")
        );
    } else {
        println!("execution {}", execution.id);
        println!("  work_item: {}", execution.work_item_id);
        println!("  kind:      {}", execution.kind);
        println!("  status:    {}", execution.status);
        if let Some(p) = &execution.workspace_path {
            println!("  workspace: {p}");
        }
    }
}

/// Resolve the path to `state.db`. Checks `BOSS_DB_PATH` env var
/// first (the same override the engine uses), then falls back to the
/// default under `state_root` (which itself defaults to
/// `$HOME/Library/Application Support/Boss`). The explicit
/// `state_root` arg takes priority over `BOSS_DB_PATH`.
pub(crate) fn resolve_db_path(state_root: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(root) = state_root {
        return Ok(root.join("state.db"));
    }
    if let Some(path) = std::env::var_os("BOSS_DB_PATH") {
        return Ok(PathBuf::from(path));
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| anyhow::anyhow!("cannot resolve Boss state.db: HOME is unset; pass --state-root"))?;
    Ok(PathBuf::from(home).join("Library/Application Support/Boss/state.db"))
}

/// Open an existing database for inspection without running migrations.
pub(crate) fn open_state_db_read_only(state_root: Option<PathBuf>) -> Result<WorkDb> {
    WorkDb::open_read_only(resolve_db_path(state_root)?).context("opening state.db for inspection")
}

/// Resolve `state.db`'s path via [`resolve_db_path`] and open it. This bundles
/// the `resolve_db_path` + [`WorkDb::open_existing`] pair that every direct-DB command
/// (`comments`, `work executions`, `executions prune`, `hosts`, …) repeats,
/// attaching the standard `"opening state.db"` context on failure.
pub(crate) fn open_state_db(state_root: Option<PathBuf>) -> Result<WorkDb> {
    let db_path = resolve_db_path(state_root)?;
    WorkDb::open_existing(db_path).context("opening state.db")
}

fn print_executions_prune(
    json: bool,
    dry_run: bool,
    older_than_days: i64,
    keep_per_work_item: u32,
    deleted: u64,
    driver_homes_reclaimed: u64,
) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "deleted": deleted,
                "driver_homes_reclaimed": driver_homes_reclaimed,
                "dry_run": dry_run,
                "older_than_days": older_than_days,
                "keep_per_work_item": keep_per_work_item,
            })
        );
    } else if dry_run {
        println!(
            "would delete {} terminal execution row(s) older than {}d (keeping {} most recent per work item)",
            deleted, older_than_days, keep_per_work_item
        );
    } else {
        println!(
            "deleted {} terminal execution row(s) older than {}d (kept {} most recent per work item); reclaimed {} driver home(s)",
            deleted, older_than_days, keep_per_work_item, driver_homes_reclaimed
        );
    }
}

fn executions_prune_from_db(
    json: bool,
    state_root: Option<PathBuf>,
    older_than_days: i64,
    keep_per_work_item: u32,
    dry_run: bool,
) -> Result<()> {
    let db = open_state_db(state_root)?;
    let policy = boss_engine::work::ExecutionRetentionPolicy {
        max_age_secs: older_than_days.saturating_mul(24 * 60 * 60),
        keep_per_work_item,
    };
    let now_epoch = now_epoch_ms() as i64 / 1000;
    let outcome = db
        .prune_terminal_executions(policy, now_epoch, dry_run)
        .context("pruning terminal executions")?;
    print_executions_prune(
        json,
        dry_run,
        older_than_days,
        keep_per_work_item,
        outcome.deleted,
        outcome.driver_homes_reclaimed,
    );
    Ok(())
}

/// `bossctl executions prune` — on-demand retention cleanup of terminal
/// `work_executions` rows. Runs the pass through the running engine's client
/// API; `state.db` is used only when the engine reports that
/// `client_operator_api` or `operator_retention_pass` is off.
async fn executions_prune(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    older_than_days: i64,
    keep_per_work_item: u32,
    dry_run: bool,
) -> Result<()> {
    let policy = retention_api::RetentionPolicy {
        max_age_secs: older_than_days.saturating_mul(24 * 60 * 60),
        max_total_bytes: 0,
        keep_per_work_item,
    };
    if let Some(report) = retention_api::run_retention_pass(
        socket_path,
        state_root.as_deref(),
        retention_api::RetentionTarget::Executions,
        policy,
        dry_run,
    )
    .await?
    {
        print_executions_prune(
            json,
            dry_run,
            older_than_days,
            keep_per_work_item,
            report.deleted,
            report.driver_homes_reclaimed,
        );
        return Ok(());
    }
    executions_prune_from_db(json, state_root, older_than_days, keep_per_work_item, dry_run)
}

const LIST_ATTACHMENTS_PATH: &str = "/boss.client.v1.BoardService/ListAttachments";
/// `bossctl attachments list` — stored screenshot evidence, newest first.
///
/// Uses `BoardService.ListAttachments` over the engine's client API; falls back
/// to the previous direct `state.db` read **only** when the engine reports
/// `client_operator_api` disabled.
async fn attachments_list(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    work_item: Option<String>,
) -> Result<()> {
    let api = api_client::ApiClient::connect_for_state(
        socket_path,
        state_root.as_deref(),
        api_client::PermissionHint::CoordinatorAllowed,
    )
    .await?;
    let client = api.board_client();
    let mut offset = 0u64;
    let mut fetched_any = false;
    let mut attachments: Vec<boss_protocol::WorkAttachment> = Vec::new();
    loop {
        let outcome = api
            .call_domain_outcome(LIST_ATTACHMENTS_PATH, || {
                let mut client = client.clone();
                let body = boss_protocol_client::v1::ListAttachmentsRequest {
                    work_item_id: work_item.clone(),
                    offset,
                };
                async move { client.list_attachments(api_client::request(body)).await }
            })
            .await?;
        match outcome {
            api_client::ApiCallOutcome::Ok(response) => {
                fetched_any = true;
                let response = response.into_inner();
                let next_offset = response.next_offset;
                let page: Vec<boss_protocol::WorkAttachment> = response
                    .attachments
                    .into_iter()
                    .map(boss_protocol_client_convert::attachment_from_proto)
                    .collect::<Result<_, _>>()?;
                attachments.extend(page);
                match next_offset {
                    Some(next) if next > offset => offset = next,
                    Some(_) => {
                        bail!("server returned non-advancing pagination offset for ListAttachments")
                    }
                    None => return render_attachments_list(json, &attachments),
                }
            }
            api_client::ApiCallOutcome::DisabledByFlag { flag, message } => {
                if fetched_any {
                    bail!(
                        "engine disabled `{LIST_ATTACHMENTS_PATH}` mid-read: {message}; run `bossctl flags set {flag} on`"
                    );
                }
                return attachments_list_from_db(json, state_root, work_item);
            }
        }
    }
}

/// Direct `state.db` read for `attachments list`, kept only while the
/// `client_operator_api` kill switch is off.
fn attachments_list_from_db(json: bool, state_root: Option<PathBuf>, work_item: Option<String>) -> Result<()> {
    let db = open_state_db(state_root)?;
    let attachments = match work_item {
        Some(id) => {
            let id = db
                .resolve_work_item_ref_strict(&id)
                .map_err(|err| anyhow::anyhow!("{err}"))?;
            db.list_work_attachments_for_work_item(&id)
                .context("listing attachments for work item")?
        }
        None => db.list_all_work_attachments().context("listing attachments")?,
    };
    render_attachments_list(json, &attachments)
}

fn render_attachments_list(json: bool, attachments: &[boss_protocol::WorkAttachment]) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(attachments)?);
        return Ok(());
    }
    if attachments.is_empty() {
        println!("no stored attachments");
        return Ok(());
    }
    for attachment in attachments {
        let state = if attachment.is_reclaimed() {
            "reclaimed"
        } else {
            "stored"
        };
        let caption = if attachment.caption.is_empty() {
            attachment.source_name.as_str()
        } else {
            attachment.caption.as_str()
        };
        println!(
            "{}  {}  {}  {}x{}  {}B  {state}  {caption}",
            attachment.id,
            attachment.work_item_id,
            attachment.execution_id,
            attachment.pixel_width,
            attachment.pixel_height,
            attachment.size_bytes,
        );
    }
    Ok(())
}

fn print_attachments_sweep(
    json: bool,
    dry_run: bool,
    older_than_days: u64,
    max_total_bytes: u64,
    outcome: &boss_protocol_client_operator::v1::RetentionReport,
) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "scanned": outcome.scanned,
                "reclaimed_rows": outcome.reclaimed_rows,
                "deleted_blobs": outcome.deleted_blobs,
                "reclaimed_bytes": outcome.reclaimed_bytes,
                "skipped_live": outcome.skipped_live,
                "kept_in_policy": outcome.kept_in_policy,
                "orphans_deleted": outcome.orphans_deleted,
                "errors": outcome.errors,
                "dry_run": dry_run,
                "older_than_days": older_than_days,
                "max_total_bytes": max_total_bytes,
            })
        );
    } else if dry_run {
        println!(
            "would reclaim {} attachment(s) ({} bytes, {} blob(s)) and {} orphan blob(s); scanned={}, skipped_live={}, kept_in_policy={}",
            outcome.reclaimed_rows,
            outcome.reclaimed_bytes,
            outcome.deleted_blobs,
            outcome.orphans_deleted,
            outcome.scanned,
            outcome.skipped_live,
            outcome.kept_in_policy
        );
    } else {
        println!(
            "reclaimed {} attachment(s) ({} bytes, {} blob(s)) and {} orphan blob(s); scanned={}, skipped_live={}, kept_in_policy={}, errors={}",
            outcome.reclaimed_rows,
            outcome.reclaimed_bytes,
            outcome.deleted_blobs,
            outcome.orphans_deleted,
            outcome.scanned,
            outcome.skipped_live,
            outcome.kept_in_policy,
            outcome.errors
        );
    }
}

async fn attachments_sweep_from_db(
    json: bool,
    state_root: Option<PathBuf>,
    older_than_days: u64,
    max_total_bytes: u64,
    dry_run: bool,
) -> Result<()> {
    let store_root = resolve_db_path(state_root.clone())?
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| anyhow::anyhow!("cannot resolve the Boss state root from the state.db path"))?;
    let db = open_state_db(state_root)?;
    let store = boss_engine::attachments::AttachmentStore::under_state_root(&store_root);
    let policy = boss_engine::attachments::AttachmentRetentionPolicy::new(
        std::time::Duration::from_secs(older_than_days.saturating_mul(24 * 60 * 60)),
        max_total_bytes,
    );
    let outcome =
        boss_engine::attachment_retention_sweep::run_one_pass_with_policy(&db, &store, &policy, dry_run).await;
    let report = boss_protocol_client_operator::v1::RetentionReport {
        scanned: outcome.scanned,
        reclaimed_rows: outcome.reclaimed_rows,
        deleted_blobs: outcome.deleted_blobs,
        reclaimed_bytes: outcome.reclaimed_bytes,
        skipped_live: outcome.skipped_live,
        kept_in_policy: outcome.kept_in_policy,
        orphans_deleted: outcome.orphans_deleted,
        errors: outcome.errors,
        ..Default::default()
    };
    print_attachments_sweep(json, dry_run, older_than_days, max_total_bytes, &report);
    Ok(())
}

/// `bossctl attachments sweep` — on-demand evidence retention. Mirrors
/// [`homes::homes_sweep`]: same age + total-bytes policy shape, same
/// `--dry-run`. Runs the pass through the running engine's client API;
/// `state.db` is used only when the engine reports that
/// `client_operator_api` or `operator_retention_pass` is off.
async fn attachments_sweep(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    older_than_days: u64,
    max_total_bytes: u64,
    dry_run: bool,
) -> Result<()> {
    let policy = retention_api::RetentionPolicy {
        max_age_secs: older_than_days.saturating_mul(24 * 60 * 60).min(i64::MAX as u64) as i64,
        max_total_bytes,
        keep_per_work_item: 0,
    };
    if let Some(report) = retention_api::run_retention_pass(
        socket_path,
        state_root.as_deref(),
        retention_api::RetentionTarget::Attachments,
        policy,
        dry_run,
    )
    .await?
    {
        print_attachments_sweep(json, dry_run, older_than_days, max_total_bytes, &report);
        return Ok(());
    }
    attachments_sweep_from_db(json, state_root, older_than_days, max_total_bytes, dry_run).await
}

/// Format a millisecond timestamp as a human-friendly relative age
/// string ("3m ago", "2h ago", "never"). Shown next to each metric
/// in the `list` / `show` output.
fn format_age_ms(ts_ms: i64, now_ms: u128) -> String {
    if ts_ms <= 0 {
        return "(never)".into();
    }
    let now_i64 = now_ms as i64;
    let diff_ms = now_i64.saturating_sub(ts_ms);
    if diff_ms < 0 {
        return "(just now)".into();
    }
    let diff_s = diff_ms / 1000;
    if diff_s < 60 {
        return format!("({}s ago)", diff_s);
    }
    let diff_m = diff_s / 60;
    if diff_m < 60 {
        return format!("({}m ago)", diff_m);
    }
    let diff_h = diff_m / 60;
    if diff_h < 24 {
        return format!("({}h ago)", diff_h);
    }
    let diff_d = diff_h / 24;
    format!("({}d ago)", diff_d)
}

/// A unified metric row for rendering, covering both counters and
/// gauges loaded from `state.db`.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct MetricRow {
    name: String,
    description: String,
    kind: &'static str,
    value: i64,
    timestamp_ms: i64,
    stale: bool,
}

fn load_metric_rows(db_path: PathBuf, prefix: Option<&str>) -> Result<Vec<MetricRow>> {
    let db = WorkDb::open_existing(db_path).context("opening state.db")?;
    let (counters, gauges) = db.metrics_load_all().context("reading metrics from state.db")?;

    let mut rows: Vec<MetricRow> = counters
        .into_iter()
        .map(|c| {
            MetricRow::builder()
                .name(c.name)
                .description(c.description)
                .kind("counter")
                .value(c.value as i64)
                .timestamp_ms(c.updated_at_ms)
                .stale(false)
                .build()
        })
        .chain(gauges.into_iter().map(|g| {
            MetricRow::builder()
                .name(g.name)
                .description(g.description)
                .kind("gauge")
                .value(g.value)
                .timestamp_ms(g.observed_at_ms)
                .stale(false)
                .build()
        }))
        .collect();

    if let Some(p) = prefix {
        rows.retain(|r| r.name.starts_with(p));
    }
    rows.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(rows)
}

fn print_metric_row_short(row: &MetricRow, now_ms: u128, name_width: usize) {
    let age = format_age_ms(row.timestamp_ms, now_ms);
    let stale_tag = if row.stale { " [stale]" } else { "" };
    println!(
        "{:<width$}  {:>12}  {:>10}  {}{}",
        row.name,
        row.value,
        age,
        row.kind,
        stale_tag,
        width = name_width,
    );
}

fn metric_row_from_live(entry: MetricLiveEntry) -> MetricRow {
    let kind = match entry.kind.as_str() {
        "counter" => "counter",
        _ => "gauge",
    };
    MetricRow::builder()
        .name(entry.name)
        .description(entry.description)
        .kind(kind)
        .value(entry.value)
        .timestamp_ms(entry.timestamp_ms)
        .stale(entry.stale)
        .build()
}

fn print_metric_rows(json: bool, rows: Vec<MetricRow>) {
    let now = now_epoch_ms();
    if json {
        let entries: Vec<serde_json::Value> = rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "name": r.name,
                    "description": r.description,
                    "kind": r.kind,
                    "value": r.value,
                    "timestamp_ms": r.timestamp_ms,
                    "stale": r.stale,
                })
            })
            .collect();
        println!("{}", serde_json::json!({ "metrics": entries }));
    } else if rows.is_empty() {
        println!("no metrics in state.db (engine may not have flushed yet)");
    } else {
        let name_width = rows.iter().map(|r| r.name.len()).max().unwrap_or(0);
        for row in &rows {
            print_metric_row_short(row, now, name_width);
        }
    }
}

fn metrics_list_from_db(json: bool, state_root: Option<PathBuf>, prefix: Option<&str>) -> Result<()> {
    let db_path = resolve_db_path(state_root)?;
    let rows = load_metric_rows(db_path, prefix)?;
    print_metric_rows(json, rows);
    Ok(())
}

async fn metrics_list(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    prefix: Option<&str>,
) -> Result<()> {
    if let Some(entries) =
        metrics_api::list_metrics(socket_path, state_root.as_deref(), prefix.map(str::to_owned), false).await?
    {
        let rows = entries.into_iter().map(metric_row_from_live).collect();
        print_metric_rows(json, rows);
        return Ok(());
    }
    metrics_list_from_db(json, state_root, prefix)
}

fn print_stored_metric_show(json: bool, name: &str, row: Option<&MetricRow>) {
    let now = now_epoch_ms();
    match row {
        None => {
            if json {
                println!("{}", serde_json::json!({ "entry": null, "name": name }));
            } else {
                println!("metric not found: {name}");
                println!("  (engine may not have flushed yet; try --live to read in-memory value)");
            }
        }
        Some(r) => {
            let age = format_age_ms(r.timestamp_ms, now);
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "entry": {
                            "name": r.name,
                            "description": r.description,
                            "kind": r.kind,
                            "value": r.value,
                            "timestamp_ms": r.timestamp_ms,
                            "stale": r.stale,
                        }
                    })
                );
            } else {
                let stale_tag = if r.stale {
                    "  [stale: not registered by current engine]"
                } else {
                    ""
                };
                println!("{}{}", r.name, stale_tag);
                println!("  description:   {}", r.description);
                println!("  kind:          {}", r.kind);
                println!("  value:         {}", r.value);
                println!("  last_updated:  {age}");
            }
        }
    }
}

fn metrics_show_from_db(json: bool, state_root: Option<PathBuf>, name: &str) -> Result<()> {
    let db_path = resolve_db_path(state_root)?;
    let rows = load_metric_rows(db_path, None)?;
    let row = rows.iter().find(|r| r.name == name);
    print_stored_metric_show(json, name, row);
    Ok(())
}

async fn metrics_show(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    name: &str,
    live: bool,
) -> Result<()> {
    // `--live` has always ignored `--state-root`; keep that contract.
    let api_state_root = if live { None } else { state_root.as_deref() };
    if let Some(entries) = metrics_api::list_metrics(socket_path, api_state_root, Some(name.to_owned()), live).await? {
        if live {
            let entry = entries.into_iter().find(|entry| entry.name == name);
            print_metric_live_entry(json, name, entry.as_ref());
        } else {
            let row = entries
                .into_iter()
                .find(|entry| entry.name == name)
                .map(metric_row_from_live);
            print_stored_metric_show(json, name, row.as_ref());
        }
        return Ok(());
    }
    if live {
        return metrics_show_live(socket_path, json, name.to_owned()).await;
    }
    metrics_show_from_db(json, state_root, name)
}

async fn metrics_show_live(socket_path: &Option<String>, json: bool, name: String) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::MetricsShowLive { name: name.clone() })
        .await
        .context("sending MetricsShowLive")?;
    match response {
        FrontendEvent::MetricsShowLiveResult { entry } => {
            print_metric_live_entry(json, &name, entry.as_ref());
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected metrics show --live: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

fn print_metric_live_entry(json: bool, name: &str, entry: Option<&MetricLiveEntry>) {
    let now = now_epoch_ms();
    match entry {
        None => {
            if json {
                println!("{}", serde_json::json!({ "entry": null, "name": name }));
            } else {
                println!("metric not found: {name}");
                println!("  (not registered in the current engine binary)");
            }
        }
        Some(e) => {
            let age = format_age_ms(e.timestamp_ms, now);
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "entry": {
                            "name": e.name,
                            "description": e.description,
                            "kind": e.kind,
                            "value": e.value,
                            "timestamp_ms": e.timestamp_ms,
                            "stale": e.stale,
                            "source": "live",
                        }
                    })
                );
            } else {
                let stale_tag = if e.stale {
                    "  [stale: not registered by current engine]"
                } else {
                    ""
                };
                println!("{}{}", e.name, stale_tag);
                println!("  description:   {}", e.description);
                println!("  kind:          {}  (live — read from in-memory atomic)", e.kind);
                println!("  value:         {}", e.value);
                println!("  last_updated:  {age}");
            }
        }
    }
}

/// GitHub's hourly quota for a personal token, on each of the two
/// independently-metered buckets. Rates are printed against this so the
/// table answers "over or under budget" without the reader doing the
/// division.
const GITHUB_HOURLY_BUDGET: f64 = 5000.0;

/// Convert a spend and an observed span into a points-per-hour rate.
///
/// Divides by the span the data *actually* covers, not by the requested
/// look-back: an engine that has been running the instrumented build for
/// 20 minutes, queried with `--hours 24`, would otherwise report a rate
/// ~70x under the truth. A span shorter than a minute is not a usable
/// denominator (one burst would extrapolate to an absurd rate), so it
/// reports `None` rather than a confident wrong number.
fn points_per_hour(points: i64, span_ms: i64) -> Option<f64> {
    if span_ms < 60_000 {
        return None;
    }
    Some(points as f64 * 3_600_000.0 / span_ms as f64)
}

fn render_github_usage(
    json: bool,
    hours: u32,
    since_ms: i64,
    span_ms: i64,
    buckets: Vec<metrics_api::GithubUsageBucket>,
) {
    if json {
        let entries: Vec<serde_json::Value> = buckets
            .iter()
            .map(|b| {
                serde_json::json!({
                    "caller": b.caller,
                    "api": b.api,
                    "calls": b.calls,
                    "points": b.points,
                    "calls_without_reading": b.calls_without_reading,
                    "errors": b.errors,
                    "rate_limited": b.rate_limited,
                    "points_per_hour": points_per_hour(b.points, span_ms),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({
                "since_epoch_ms": since_ms,
                "observed_span_ms": span_ms,
                "hourly_budget": GITHUB_HOURLY_BUDGET,
                "usage": entries,
            })
        );
        return;
    }

    if buckets.is_empty() {
        println!("no github_api_calls rows in the last {hours}h (engine may not have made a call yet)");
        return;
    }

    let span_hours = span_ms as f64 / 3_600_000.0;
    println!("GitHub API usage — {span_hours:.2}h observed (requested {hours}h look-back)");
    println!();
    let name_width = buckets.iter().map(|b| b.caller.len()).max().unwrap_or(10).max(10);
    println!(
        "{:<width$}  {:>8}  {:>8}  {:>9}  {:>11}  {:>7}  {:>7}",
        "SUBSYSTEM",
        "API",
        "CALLS",
        "UNITS",
        "UNITS/HR",
        "ERRORS",
        "429s",
        width = name_width,
    );
    for b in &buckets {
        let rate = match points_per_hour(b.points, span_ms) {
            Some(rate) => format!("{rate:.0}"),
            None => "—".to_owned(),
        };
        println!(
            "{:<width$}  {:>8}  {:>8}  {:>9}  {:>11}  {:>7}  {:>7}",
            b.caller,
            b.api,
            b.calls,
            b.points,
            rate,
            b.errors,
            b.rate_limited,
            width = name_width,
        );
    }

    // Per-bucket totals: GraphQL and REST have separate 5000/hour
    // budgets, so a combined total would compare against a limit that
    // does not exist.
    println!();
    for api in ["graphql", "rest", "cli"] {
        let points: i64 = buckets.iter().filter(|b| b.api == api).map(|b| b.points).sum();
        let calls: i64 = buckets.iter().filter(|b| b.api == api).map(|b| b.calls).sum();
        if calls == 0 {
            continue;
        }
        match points_per_hour(points, span_ms) {
            Some(rate) => {
                let pct = rate / GITHUB_HOURLY_BUDGET * 100.0;
                let verdict = if rate > GITHUB_HOURLY_BUDGET {
                    "OVER BUDGET"
                } else {
                    "within budget"
                };
                println!("{api:>8}: {calls} calls, {points} units → {rate:.0}/hr ({pct:.0}% of 5000/hr) — {verdict}");
            }
            None => println!("{api:>8}: {calls} calls, {points} units (window too short for a rate)"),
        }
    }

    let unmeasured: i64 = buckets.iter().map(|b| b.calls_without_reading).sum();
    if unmeasured > 0 {
        println!();
        println!(
            "note: {unmeasured} call(s) carried no rateLimit reading — their spend is counted \
             as calls but contributes 0 units, so the rates above are a lower bound.",
        );
    }
}

fn metrics_github_from_db(json: bool, state_root: Option<PathBuf>, hours: u32) -> Result<()> {
    let db_path = resolve_db_path(state_root)?;
    let db = WorkDb::open_existing(db_path).context("opening state.db")?;
    let since_ms = now_epoch_ms() as i64 - (hours as i64) * 3_600_000;

    let buckets = db
        .github_api_usage_by_caller(since_ms)
        .context("reading github_api_calls from state.db")?
        .into_iter()
        .map(|bucket| metrics_api::GithubUsageBucket {
            caller: bucket.caller,
            api: bucket.api,
            calls: bucket.calls,
            points: bucket.points,
            calls_without_reading: bucket.calls_without_reading,
            errors: bucket.errors,
            rate_limited: bucket.rate_limited,
        })
        .collect();
    let window = db
        .github_api_usage_window(since_ms)
        .context("reading github_api_calls window from state.db")?;
    // A single sample spans zero time; treat the observed span as at
    // least the gap between first and last row.
    let span_ms = window.map(|(min, max)| max - min).unwrap_or(0);
    render_github_usage(json, hours, since_ms, span_ms, buckets);
    Ok(())
}

/// Per-subsystem GitHub API attribution over a time window. Queries the
/// running engine's client API; `state.db` is used only when the engine
/// reports that `client_operator_api` is off.
async fn metrics_github(
    socket_path: &Option<String>,
    json: bool,
    state_root: Option<PathBuf>,
    hours: u32,
) -> Result<()> {
    let since_ms = now_epoch_ms() as i64 - (hours as i64) * 3_600_000;
    if let Some(reply) = metrics_api::github_usage(socket_path, state_root.as_deref(), since_ms).await? {
        render_github_usage(json, hours, reply.since_epoch_ms, reply.observed_span_ms, reply.buckets);
        return Ok(());
    }
    metrics_github_from_db(json, state_root, hours)
}

fn print_metrics_reset(json: bool, name: &Option<String>, counters_reset: u64, gauges_reset: u64) {
    if json {
        println!(
            "{}",
            serde_json::json!({
                "status": "reset",
                "name": name,
                "counters_reset": counters_reset,
                "gauges_reset": gauges_reset,
            })
        );
    } else {
        match name {
            Some(n) => {
                if counters_reset == 0 && gauges_reset == 0 {
                    println!("metric not found: {n}");
                } else {
                    println!("reset {n} ({} counter(s), {} gauge(s))", counters_reset, gauges_reset);
                }
            }
            None => {
                println!(
                    "reset all metrics ({} counter(s), {} gauge(s))",
                    counters_reset, gauges_reset
                );
            }
        }
    }
}

async fn metrics_reset_legacy(socket_path: &Option<String>, json: bool, name: Option<String>) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::MetricsReset { name: name.clone() })
        .await
        .context("sending MetricsReset")?;
    match response {
        FrontendEvent::MetricsResetDone {
            name: returned_name,
            counters_reset,
            gauges_reset,
        } => {
            print_metrics_reset(json, &returned_name, counters_reset, gauges_reset);
            Ok(())
        }
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected metrics reset: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    }
}

async fn metrics_reset(socket_path: &Option<String>, json: bool, name: Option<String>) -> Result<()> {
    if let Some((returned_name, counters_reset, gauges_reset)) =
        metrics_api::reset_metrics(socket_path, name.clone()).await?
    {
        print_metrics_reset(json, &returned_name, counters_reset, gauges_reset);
        return Ok(());
    }
    metrics_reset_legacy(socket_path, json, name).await
}

/// One-shot diagnostic snapshot of the live-status pipeline. Mirrors
/// the chore acceptance criteria: per-slot picture (task running,
/// disabled flag, last trigger, last summarizer outcome, last
/// successful summary, current transcript path) plus engine build
/// SHA + ANTHROPIC_API_KEY presence.
async fn live_status_debug(socket_path: &Option<String>, json: bool) -> Result<()> {
    let mut client = connect(socket_path).await?;
    let response = client
        .send_request(&FrontendRequest::DebugLiveStatusPipeline)
        .await
        .context("sending DebugLiveStatusPipeline")?;
    let report = match response {
        FrontendEvent::LiveStatusDebugReportEvent { report } => report,
        FrontendEvent::Error { message, .. } | FrontendEvent::WorkError { message } => {
            bail!("engine rejected live-status debug: {message}")
        }
        other => bail!("engine returned unexpected response: {other:?}"),
    };

    if json {
        println!(
            "{}",
            serde_json::to_string(&report).expect("LiveStatusDebugReport serializes"),
        );
    } else {
        live_status_display::print_live_status_debug_human(&report);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
