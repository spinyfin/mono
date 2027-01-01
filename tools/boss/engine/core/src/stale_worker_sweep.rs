//! Periodic liveness backstop that detects worker slots whose `claude`
//! process is still alive but has stopped making progress, and (for the
//! non-tmux cadence fallback) reaps them.
//!
//! ## The hang this guards against
//!
//! A worker can hard-hang without its OS process dying: it backgrounds a
//! pre-push `bazel build`/`bazel test`, then idles in a self-paced loop
//! "until both gates are green". If bazel wedges (host bazel-server
//! contention, `syspolicyd` hang), the status-log files it polls for are
//! never written, the completion notification never arrives, and the
//! worker waits forever. `activity` stays `working`, the PID stays alive,
//! and the worker is indistinguishable from one doing real work. See
//! issue #976 (observed on a Crusher chore).
//!
//! [`crate::dead_pid_sweep`] cannot catch this: `kill(pid, 0)` reports
//! the parked `claude` process as perfectly healthy. The distinguishing
//! signal is *driver-originated semantic progress* — the last time a real
//! hook/JSONL event advanced the run's [`crate::semantic_progress`]
//! checkpoint, and the tri-state tool condition that checkpoint carries.
//!
//! ## Two authorities, never conflated
//!
//! Tmux decides **exact identity and death only**: is this the precise
//! session/pane Boss spawned, and is it still alive? A live pane's terminal
//! signals — `#{window_activity}` and `#{pane_current_command}` — are
//! diagnostics, never health vetoes. Both follow display repaint rather than
//! semantic work: Claude's spinner advances `window_activity` continuously
//! even while genuinely stuck, and `pane_current_command` is a presentation
//! field (Claude publishes a version string as its process title), not
//! stable process identity. A validated killer TUI can look identical to a
//! wedged one on both fields, so neither can decide "is the agent making
//! useful progress?".
//!
//! Semantic staleness — the actual health verdict — is decided entirely by
//! driver-originated evidence: the run's [`crate::semantic_progress`]
//! checkpoint (last driver event time, tri-state tool condition), the slot's
//! `activity`, any operator hold, and the driver's declared
//! [`crate::driver::ProgressFidelity`] tier. See [`classify_semantic_staleness`].
//!
//! ## Algorithm
//!
//! 1. Snapshot [`crate::live_worker_state::LiveWorkerStateRegistry`].
//! 2. Skip a held slot, a non-`Working` slot, and a terminal execution
//!    (resolving any open attention for the last case).
//! 3. Consult tmux when the run has durable tmux identity:
//!    - Session absent, token mismatched, or pane confirmed dead → existing
//!      corroborated death handling, reaped through the pane-death
//!      reconciliation path.
//!    - Pane live, or the identity probe itself failed → evaluate semantic
//!      staleness (below). A probe failure is never proof of health or
//!      death; it degrades the evidence and is itself counted and, once
//!      past `stale_threshold_secs`, raises a non-destructive attention
//!      recording whatever the semantic-progress evidence says.
//! 4. Runs without any tmux identity (no terminal inspector, or the run
//!    predates tmux columns) use the conservative cadence fallback: skip if
//!    a tool is in flight or the driver's fidelity is exempt from cadence
//!    reaping, require a stale hook timestamp and an execution beyond its
//!    grace period, then mark the execution `orphaned`, append an audit
//!    line, release the pool slot, emit a dispatch event, and kick the
//!    coordinator so stranded work is redispatched. This path already
//!    self-heals correctly for populations without tmux identity.
//!
//! ## Semantic staleness ([`classify_semantic_staleness`])
//!
//! For a `Working`, unheld, non-terminal, tmux-identified (live-or-probe-
//! failed) slot:
//!
//! - Tool condition `in_flight` or `yielded` ⇒ healthy for this sweep,
//!   however old the checkpoint — a long tool call (a multi-hour `bazel
//!   build`) can run with no intervening event, and reaping that would break
//!   real work. The silence is not unbounded: [`crate::hung_worker`] asks the
//!   worker about it.
//! - A checkpoint inside `stale_threshold_secs` ⇒ healthy.
//! - No checkpoint at all, or tool condition durably `unknown` ⇒ degraded
//!   evidence — there is not enough evidence to judge staleness either way.
//!   Never destructive; raises a degraded-evidence attention once past the
//!   threshold.
//! - The driver's [`crate::driver::ProgressFidelity`] tier below `Rich` ⇒
//!   degraded evidence. Local dispatch refuses those drivers, so a
//!   below-`Rich` live slot cannot support cadence-based judgement and is
//!   surfaced rather than silently skipped.
//! - Tool condition `idle` and the checkpoint predates `stale_threshold_secs`,
//!   on a `Rich` driver ⇒ genuinely stale. Raises (or updates) the
//!   `stale_worker` attention with the session's attach command. If the same
//!   checkpoint ALSO predates [`DEFAULT_AUTO_REAP_THRESHOLD_SECS`] (matching
//!   `DEFAULT_STALE_THRESHOLD_SECS`, or [`LEGACY_AUTO_REAP_THRESHOLD_SECS`]
//!   (two hours) when the `hung_wait_probe_retry_escalate` kill switch is off),
//!   the sweep does not stop at the attention — see the next section.
//!
//! ## Awake-time idle
//!
//! When `stale_worker_awake_idle` is on (the default), idle age is observed
//! awake time from the host-timing ledger, not wall-clock elapsed. Sleep,
//! engine-down gaps, and other unobserved periods add no idle. A 60-second
//! wake grace ([`crate::work::STALE_WORKER_WAKE_GRACE_SECS`]) starts at the
//! first bracket that observes suspension so resumed workers can emit
//! progress before an idle stop. Timing errors, parse failures, and
//! unobserved time that reset the awake total are not a health verdict: the
//! sweep neither raises nor resolves `stale_worker` attention, and does not
//! count the slot as alive and working, until wall-clock evidence is also
//! healthy (recent progress, or a tool in flight or yielded) or enough awake
//! idle has been observed. Turning the flag off restores wall-clock idle
//! accounting.
//!
//! ## Token-verified auto-reap
//!
//! A `Working`, unheld, `Rich`, tmux-confirmed-live slot that reads
//! `SemanticStaleness::Stale` against `stale_threshold_secs` is re-classified
//! against `auto_reap_threshold_secs` (default [`DEFAULT_AUTO_REAP_THRESHOLD_SECS`],
//! or [`LEGACY_AUTO_REAP_THRESHOLD_SECS`] when `hung_wait_probe_retry_escalate`
//! is disabled). If it clears that bar too, [`attempt_auto_reap`] re-verifies
//! the candidate ONE more time, right before acting, rather than trusting the
//! classification this pass already made — possibly several `.await`s earlier:
//!
//! 1. A fresh [`WorkerTerminalInspector::inspect`] call. tmux's own
//!    dead/alive classification embeds the spawn-token check
//!    ([`DeadPaneEvidence::SpawnTokenMismatch`]), so requiring a fresh
//!    `Alive` result here is what makes the reap "token-verified" — it does
//!    not trust the identity this pass established earlier.
//! 2. A fresh [`crate::live_worker_state::LiveWorkerStateRegistry::semantic_progress_for_slot`]
//!    / [`crate::live_worker_state::LiveWorkerStateRegistry::progress_fidelity_for_slot`]
//!    read, reclassified with [`classify_semantic_staleness`] against
//!    `DEFAULT_AUTO_REAP_THRESHOLD_SECS`.
//!
//! A hold (checked both at the top of the per-slot loop and again just before
//! destructive action), a new driver
//! event, a tool going in flight, a durably-unknown tool condition, a
//! failed probe, or a changed/dead tmux identity all block the reap — the
//! candidate falls back to the ordinary non-destructive `genuinely_stuck`
//! attention and is reconsidered next pass. Only once the recheck itself
//! reconfirms `Stale` does [`execute_auto_reap`] run, in this order: a
//! recovery backup of uncommitted workspace work, marking the execution
//! orphaned and appending the `[engine-reconcile]` audit line, tearing down
//! driver-owned state, the token-verified tmux reap
//! ([`StaleWorkerReaper::reap_worker`] — the exact teardown `bossctl agents
//! stop` performs), guarded worker-slot release, then cube-lease release.
//!
//! ## Cadence
//!
//! Runs every 60 seconds and fires once immediately on boot (same
//! pattern as [`crate::dead_pid_sweep`] / [`crate::orphan_sweep`]).
//!
//! ## Observability independent of reaping
//!
//! [`StaleWorkerSweepOutcome::has_activity`] fires on any of a stuck
//! candidate, a probe failure, degraded evidence, or an uncorroborated dead
//! inference — not only on `reaped > 0` — so a pass that raises attention
//! without reaping anything is still logged.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use boss_host_suspension::HostClock;
use boss_protocol::WorkerActivity;
use boss_tmux::Tmux;

use crate::coordinator::ExecutionCoordinator;
use crate::dispatch_events::{DispatchEvent, DispatchEventSink, Outcome, Stage};
use crate::driver::ProgressFidelity;
use crate::hold_registry::HoldRegistry;
use crate::live_worker_state::{LiveWorkerStateRegistry, iso8601_utc};
use crate::semantic_progress::SemanticToolCondition;
use crate::work::{ObservedHostIdle, WorkDb};
#[cfg(test)]
use boss_execution_contracts::worker_id_for_slot;
use boss_execution_contracts::{CubeClient, try_worker_id_for_slot};

pub use boss_engine_storage_values::attention_kinds::STALE_WORKER_ATTENTION_KIND;

/// Why a tmux pane is classified dead. Only [`DeadPaneEvidence::PaneExited`]
/// observed a process exit; the other two are derived from session identity
/// and must be corroborated with [`crate::durable_liveness`] before reaping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadPaneEvidence {
    /// tmux reported `#{pane_dead} == 1`.
    PaneExited { pane_dead_status: Option<String> },
    /// The session name is absent from `list-sessions`.
    SessionAbsent,
    /// The live session's spawn token does not match the run row.
    SpawnTokenMismatch,
}

impl DeadPaneEvidence {
    pub(crate) fn requires_pid_corroboration(&self) -> bool {
        !matches!(self, Self::PaneExited { .. })
    }

    fn reap_reason(&self, session_name: &str) -> String {
        match self {
            Self::PaneExited {
                pane_dead_status: Some(status),
            } => format!("tmux pane dead in session {session_name}: pane_dead_status={status}"),
            Self::PaneExited { pane_dead_status: None } => format!("tmux pane dead in session {session_name}"),
            Self::SessionAbsent => {
                format!("tmux session {session_name} is absent from list-sessions")
            }
            Self::SpawnTokenMismatch => {
                format!("tmux session {session_name} spawn token does not match the run row")
            }
        }
    }
}

/// Tmux evidence for one worker pane. Decides exact identity and death
/// only — never a health verdict. `window_activity_epoch_secs` and
/// `pane_current_command` are carried for operator diagnostics (they can
/// help someone inspecting a session) and are never read by
/// [`classify_semantic_staleness`] or anything upstream of it: tmux's
/// `#{window_activity}` follows display repaint (Claude's spinner advances
/// it continuously even while semantically stuck) and
/// `#{pane_current_command}` is a presentation field (Claude publishes a
/// version string as its process title), not stable process identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalLiveness {
    /// The session and its token are present and the pane is still live.
    Alive {
        session_name: String,
        /// Diagnostic only. tmux's epoch-second `#{window_activity}` value.
        /// `None` when the field was unreadable or unparseable — missing
        /// diagnostics never fail the identity probe.
        window_activity_epoch_secs: Option<i64>,
        /// Diagnostic only. tmux's `#{pane_current_command}`.
        pane_current_command: Option<String>,
    },
    /// The session is absent, its token no longer matches, or tmux retained
    /// the pane after its agent process exited.
    Dead {
        session_name: String,
        evidence: DeadPaneEvidence,
    },
}

/// Why a `Working` slot's staleness cannot be judged from driver evidence.
/// Never destructive on its own; [`SemanticStaleness::DegradedEvidence`]
/// raises a non-destructive attention once past `stale_threshold_secs`
/// rather than being silently skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DegradedEvidenceReason {
    /// No driver event has ever established idle/in-flight for this run —
    /// no [`crate::semantic_progress::SemanticProgressCheckpoint`] at all,
    /// or one whose tool condition is still
    /// [`crate::semantic_progress::SemanticToolCondition::Unknown`].
    ToolConditionUnknown,
    /// The driver's declared [`crate::driver::ProgressFidelity`] tier is
    /// below `Rich`. Local (tmux-hosted) dispatch is expected to supply
    /// `Rich` progress; a lower tier cannot support cadence-based
    /// judgement, so it is surfaced rather than silently exempted.
    FidelityBelowRich,
}

/// Semantic staleness verdict for a `Working`, unheld, non-terminal,
/// tmux-identified slot (live pane or a failed identity probe — see
/// [`classify_semantic_staleness`]). Computed entirely from
/// driver-originated evidence: [`crate::semantic_progress::SemanticToolCondition`],
/// the semantic-progress checkpoint's timestamp, and
/// [`crate::driver::ProgressFidelity`]. Tmux terminal signals never appear
/// here — see [`TerminalLiveness`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticStaleness {
    /// A tool is in flight, or the last driver-originated event is inside
    /// `stale_threshold_secs`.
    Healthy,
    DegradedEvidence(DegradedEvidenceReason),
    /// `Rich` driver, tool durably idle, and the last driver-originated
    /// event predates `stale_threshold_secs`.
    Stale {
        progress_at: String,
    },
}

/// Classify a `Working` slot's semantic staleness from driver-originated
/// evidence alone. `progress_at`/`tool_condition` come from
/// [`crate::live_worker_state::LiveWorkerStateRegistry::semantic_progress_for_slot`]
/// (`None`/[`SemanticToolCondition::Unknown`] for a slot with no recorded
/// checkpoint); `fidelity` from
/// [`crate::live_worker_state::LiveWorkerStateRegistry::progress_fidelity_for_slot`].
/// `started_at` is the execution's own `started_epoch`, formatted with
/// [`iso8601_utc`] — the clock a run with no checkpoint at all is judged
/// against, so "no driver evidence yet" is gated by `stale_threshold_secs`
/// the same as every other verdict rather than firing right after
/// [`STALE_GRACE_SECS`].
///
/// `in_flight` is unconditionally healthy however old the checkpoint is: a
/// long foreground tool call (a multi-minute `bazel build`) can run with no
/// intervening event, and reaping that would break real work. The guard is
/// the durable checkpoint's tool condition, not a transient hook-derived
/// `current_tool` field.
pub fn classify_semantic_staleness(
    tool_condition: SemanticToolCondition,
    progress_at: Option<&str>,
    started_at: &str,
    fidelity: ProgressFidelity,
    now_epoch_secs: i64,
    stale_threshold_secs: i64,
) -> SemanticStaleness {
    if matches!(
        tool_condition,
        SemanticToolCondition::InFlight | SemanticToolCondition::Yielded
    ) {
        return SemanticStaleness::Healthy;
    }
    let effective_at = progress_at.unwrap_or(started_at);
    let stale_cutoff = iso8601_utc(now_epoch_secs - stale_threshold_secs);
    if effective_at >= stale_cutoff.as_str() {
        return SemanticStaleness::Healthy;
    }
    if fidelity != ProgressFidelity::Rich {
        return SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::FidelityBelowRich);
    }
    match tool_condition {
        SemanticToolCondition::InFlight | SemanticToolCondition::Yielded => {
            unreachable!("in_flight returned Healthy above")
        }
        SemanticToolCondition::Unknown => {
            SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::ToolConditionUnknown)
        }
        SemanticToolCondition::Idle => SemanticStaleness::Stale {
            progress_at: effective_at.to_owned(),
        },
    }
}

/// Reads terminal liveness evidence for a run. An unavailable probe is an
/// error, not death: the sweep must never convert an observation failure into
/// a destructive action.
#[async_trait::async_trait]
pub trait WorkerTerminalInspector: Send + Sync {
    async fn inspect(&self, execution_id: &str) -> Result<Option<TerminalLiveness>>;

    /// Operator-facing `tmux …` prefix for inspect/kill commands in attention items.
    fn operator_prefix(&self) -> String {
        format!("tmux -S {}", boss_tmux::TEST_SOCKET_PATH)
    }

    /// Operator-facing `tmux …` prefix for `execution_id`'s specific run —
    /// the durable socket, unless that run's recorded identity still lives
    /// on the pre-move `-L boss` server, in which case a command addressed
    /// there instead. Defaults to [`Self::operator_prefix`] for implementors
    /// (including test stubs) that never route by run.
    fn operator_prefix_for_run(&self, execution_id: &str) -> String {
        let _ = execution_id;
        self.operator_prefix()
    }

    /// Operator-facing attach command for an execution's session.
    fn attach_session_command_for_run(&self, execution_id: &str, session_name: &str) -> String {
        format!(
            "{} attach-session -t {}",
            self.operator_prefix_for_run(execution_id),
            boss_tmux::quote_for_shell(session_name)
        )
    }
}

/// Confirmed death for inferred tmux evidence: an observed pane exit, or
/// session-absent / token-mismatch whose durable PID is not alive.
/// Shared with the live-status refresh guard so both paths apply one
/// standard for "dead".
pub(crate) fn inferred_death_is_confirmed(
    work_db: &WorkDb,
    evidence: &DeadPaneEvidence,
    run_id: &str,
    now_epoch_secs: i64,
) -> bool {
    if !evidence.requires_pid_corroboration() {
        return true;
    }
    !crate::durable_liveness::probe_execution_worker_within(
        work_db,
        run_id,
        crate::durable_liveness::REDISPATCH_PID_TRUST_SECS,
        now_epoch_secs,
    )
    .is_alive()
}

/// Production tmux inspector. A run without tmux identity (a remote detached
/// worker) returns `None` so it takes the cadence-only path.
pub struct TmuxWorkerTerminalInspector {
    work_db: Arc<WorkDb>,
    tmux: Tmux,
    legacy_tmux: Option<Tmux>,
}

impl TmuxWorkerTerminalInspector {
    pub fn new(work_db: Arc<WorkDb>, tmux: Tmux, legacy_tmux: Option<Tmux>) -> Self {
        Self {
            work_db,
            tmux,
            legacy_tmux,
        }
    }

    fn tmux_for_run(&self, server_label: &str) -> &Tmux {
        if server_label == boss_tmux::SERVER_LABEL {
            self.legacy_tmux.as_ref().unwrap_or(&self.tmux)
        } else {
            &self.tmux
        }
    }
}

#[async_trait::async_trait]
impl WorkerTerminalInspector for TmuxWorkerTerminalInspector {
    fn operator_prefix(&self) -> String {
        self.tmux.operator_prefix()
    }

    fn operator_prefix_for_run(&self, execution_id: &str) -> String {
        match self.work_db.tmux_run_for_execution(execution_id) {
            Ok(Some(run)) => self.tmux_for_run(&run.tmux_server_label).operator_prefix(),
            Ok(None) | Err(_) => self.tmux.operator_prefix(),
        }
    }

    fn attach_session_command_for_run(&self, execution_id: &str, session_name: &str) -> String {
        match self.work_db.tmux_run_for_execution(execution_id) {
            Ok(Some(run)) => self
                .tmux_for_run(&run.tmux_server_label)
                .attach_session_command(session_name),
            Ok(None) | Err(_) => self.tmux.attach_session_command(session_name),
        }
    }

    async fn inspect(&self, execution_id: &str) -> Result<Option<TerminalLiveness>> {
        let Some(run) = self.work_db.tmux_run_for_execution(execution_id)? else {
            return Ok(None);
        };
        let tmux = self.tmux_for_run(&run.tmux_server_label);

        let session_exists = tmux
            .list_sessions()
            .await?
            .iter()
            .any(|session| session.name == run.tmux_session_name);
        let observation = crate::tmux_adoption::observe_tmux_identity(
            tmux,
            &run.tmux_session_name,
            &run.tmux_spawn_token,
            session_exists,
        )
        .await;
        crate::tmux_adoption::persist_observed_pane_state(
            &self.work_db,
            &run.execution_id,
            &run.tmux_spawn_token,
            &run.tmux_session_name,
            &observation,
        );
        match observation.adoption_state {
            boss_protocol::TmuxAdoptionState::NotTmuxHosted => {
                unreachable!("observe_tmux_identity never classifies NotTmuxHosted")
            }
            boss_protocol::TmuxAdoptionState::ProbeUnavailable => {
                anyhow::bail!("tmux identity probe unavailable for session {}", run.tmux_session_name)
            }
            boss_protocol::TmuxAdoptionState::SessionMissing => Ok(Some(TerminalLiveness::Dead {
                session_name: run.tmux_session_name,
                evidence: DeadPaneEvidence::SessionAbsent,
            })),
            boss_protocol::TmuxAdoptionState::TokenMismatch => Ok(Some(TerminalLiveness::Dead {
                session_name: run.tmux_session_name,
                evidence: DeadPaneEvidence::SpawnTokenMismatch,
            })),
            boss_protocol::TmuxAdoptionState::Adopted if observation.pane_dead == Some(true) => {
                Ok(Some(TerminalLiveness::Dead {
                    session_name: run.tmux_session_name,
                    evidence: DeadPaneEvidence::PaneExited {
                        pane_dead_status: observation.pane_dead_status,
                    },
                }))
            }
            boss_protocol::TmuxAdoptionState::Adopted => {
                // Carried for operator diagnostics only: `#{pane_current_command}`
                // is a presentation field (Claude publishes a version string as
                // its process title), so it must never be compared against the
                // driver binary to infer health. `#{window_activity}` follows
                // display repaint, not semantic work, and a missing reading
                // is `None` rather than a probe failure.
                Ok(Some(TerminalLiveness::Alive {
                    session_name: run.tmux_session_name,
                    window_activity_epoch_secs: observation.window_activity_epoch_secs,
                    pane_current_command: observation.current_command,
                }))
            }
        }
    }
}

/// Resolve any open `stale_worker` attention for the work item backing
/// `execution_id`. Used by teardown paths that have an execution id but not
/// its work item id.
pub fn resolve_stale_worker_attention(work_db: &WorkDb, execution_id: &str) {
    let Some(execution) = crate::sweep_loop::lookup_execution_or_warn(
        work_db,
        execution_id,
        "stale-worker sweep: failed to look up execution while resolving stale_worker attention",
    ) else {
        return;
    };
    resolve_stale_worker_attention_for_execution(work_db, &execution);
}

/// Resolve any open `stale_worker` attention for the work item `execution`
/// ran against — except for a `progression` execution. A progression run is
/// bound to the stuck item it diagnoses, so its teardown or timeout must not
/// clear that item's pre-existing `stale_worker` evidence.
pub(crate) fn resolve_stale_worker_attention_for_execution(work_db: &WorkDb, execution: &boss_protocol::WorkExecution) {
    if execution.kind == boss_protocol::ExecutionKind::Progression {
        return;
    }
    resolve_stale_worker_attention_for_work_item(work_db, &execution.work_item_id);
}

/// Resolve any open `stale_worker` attention for `work_item_id`.
///
/// The stale-worker sweep already has the execution row, so using this
/// variant avoids an extra execution lookup for every checked slot.
fn resolve_stale_worker_attention_for_work_item(work_db: &WorkDb, work_item_id: &str) {
    let work_item_id = work_db.owning_work_item_id(work_item_id);
    let work_item_id = work_item_id.as_str();
    if let Err(err) = work_db.resolve_external_tracker_attention(work_item_id, STALE_WORKER_ATTENTION_KIND) {
        tracing::warn!(
            work_item_id,
            ?err,
            "stale-worker sweep: failed to resolve stale-worker attention"
        );
    }
}

/// No hook event for this long while a worker is `working` with no tool
/// in flight ⇒ presumed wedged. Shared with the completion service's
/// run-done backstop, so defined below both.
pub use boss_engine_storage_values::pool_policy::DEFAULT_STALE_THRESHOLD_SECS;

/// Grace period after `started_at` (epoch seconds) during which we skip
/// staleness probing, mirroring [`crate::dead_pid_sweep::DEAD_PID_GRACE_SECS`].
/// Guards against reaping a freshly-dispatched run whose pane is still
/// spinning up and has not yet emitted its first hook.
pub const STALE_GRACE_SECS: i64 = 60;

/// Legacy two-hour auto-reap bar, restored when the
/// `hung_wait_probe_retry_escalate` kill switch is turned off.
pub const LEGACY_AUTO_REAP_THRESHOLD_SECS: i64 = 7_200;

/// Destructive auto-reap bar for a confirmed-live (tmux-verified), `Rich`,
/// `Working` slot whose tool condition is durably idle (`genuinely_stuck`).
/// Matches [`DEFAULT_STALE_THRESHOLD_SECS`] so a `genuinely_stuck` verdict
/// leads to token-verified recheck-and-reap (stop and re-dispatch) instead of
/// skipping minute after minute.
pub const DEFAULT_AUTO_REAP_THRESHOLD_SECS: i64 = DEFAULT_STALE_THRESHOLD_SECS;

/// Outcome of physical teardown after a stale-reap transition.
///
/// Reported separately from the execution's `stale_reap` guardrail event so
/// cleanup failures or retries never inflate stale-reap counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaleReapCleanupOutcome {
    Cleaned,
    Failed { detail: String },
}

/// Reaps a confirmed-stale worker's OS process tree and tears down its
/// pane/slot — the exact teardown `bossctl agents stop` performs (the
/// `release_worker_pane` path: app pane release → `reap_worker_process_tree`
/// SIGTERM/SIGKILL ladder → pool-slot release → live-state drop).
///
/// The reconcile path *must* go through this before the cube workspace
/// becomes eligible for re-lease. The original sweep released the pool
/// slot without ever killing the `claude` process, so a redispatch's
/// `any_free` lease could land in the still-occupied workspace and two
/// live workers would interleave edits in one working copy. Freeing the
/// slot while the process lives converts a false-positive cancel into a
/// workspace-sharing catastrophe; reaping first closes that gap (same
/// requirement as the `bossctl agents stop` leak in #1006; this is
/// another retire path that skipped teardown).
#[async_trait::async_trait]
pub trait StaleWorkerReaper: Send + Sync {
    /// Runtime emergency switch for recording new deliberate stop intents.
    fn record_worker_stop(&self) -> bool {
        true
    }

    /// Kill the worker process tree for `execution_id` and release its
    /// pane/slot. Idempotent: a worker already gone is a no-op.
    async fn reap_worker(&self, execution_id: &str);

    /// Like [`Self::reap_worker`], returning whether physical teardown was
    /// confirmed so callers can report physical cleanup failure separately
    /// from the stale-reap transition itself.
    async fn reap_worker_with_outcome(&self, execution_id: &str) -> StaleReapCleanupOutcome {
        self.reap_worker(execution_id).await;
        StaleReapCleanupOutcome::Cleaned
    }
}

/// Counts from one pass of the sweep; logged at `info` when a reap
/// occurs.
#[derive(Debug, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct StaleWorkerSweepOutcome {
    pub reaped: usize,
    pub alive_and_working: usize,
    /// `SemanticStaleness::Stale` — a `Rich`, `Working` slot whose tool
    /// condition is durably idle and whose semantic-progress checkpoint
    /// predates the threshold, with a live tmux identity. Raises (or
    /// updates) the `stale_worker` attention; never reaped by this module.
    pub genuinely_stuck: usize,
    pub dead: usize,
    /// The tmux identity probe returned `Err` (e.g. the tmux server is
    /// unreachable). Never treated as death or health: the slot still goes
    /// through semantic-staleness evaluation and, once past
    /// `stale_threshold_secs`, raises a probe-unavailable attention
    /// recording that cadence result. Reaping stays blocked regardless of
    /// what the cadence result says.
    pub terminal_probe_failed: usize,
    pub fresh_skipped: usize,
    pub tool_in_flight_skipped: usize,
    pub not_working_skipped: usize,
    pub grace_skipped: usize,
    /// Slots skipped because the live-state `last_event_at` predates the
    /// execution's own `started_at` — a mis-attributed event from a
    /// recycled slot (the false-positive cancel guard, defect 1).
    pub pre_start_event_skipped: usize,
    /// Slots skipped because an operator placed an explicit hold on the
    /// execution via `bossctl agents hold` (see [`crate::hold_registry`]).
    pub held_skipped: usize,
    /// Cadence-fallback slots (no tmux identity for the run) exempted
    /// because the driver's [`crate::driver::ProgressFidelity`] tier
    /// (`Coarse`/`Minimal`) is exempt from hook-cadence-based reaping —
    /// those drivers do not emit hooks reliably enough for silence to imply
    /// a stall. Distinct from [`Self::fidelity_below_rich`], which covers
    /// the same tiers on the tmux-identified path.
    pub fidelity_exempt_skipped: usize,
    /// `SemanticStaleness::DegradedEvidence(ToolConditionUnknown)` — a
    /// tmux-identified `Working` slot with no semantic-progress checkpoint
    /// at all, or one whose tool condition is still durably `unknown`.
    /// Non-destructive; raises a degraded-evidence attention once past
    /// `stale_threshold_secs`.
    pub tool_condition_unknown: usize,
    /// `SemanticStaleness::DegradedEvidence(FidelityBelowRich)` — a
    /// tmux-identified `Working` slot whose driver declares below-`Rich`
    /// progress fidelity. Local (tmux-hosted) dispatch is expected to
    /// supply `Rich` progress, so this case is surfaced with a
    /// degraded-evidence attention rather than silently exempted.
    pub fidelity_below_rich: usize,
    /// Inferred `Dead` (absent session / token mismatch) where
    /// [`crate::durable_liveness`] still reports an alive pid, so the sweep
    /// refused to reap.
    pub dead_uncorroborated: usize,
    /// A `Rich`, `Working`, tmux-confirmed-live slot cleared the two-hour
    /// [`DEFAULT_AUTO_REAP_THRESHOLD_SECS`] bar on this pass's initial
    /// classification, but [`attempt_auto_reap`]'s just-in-time recheck —
    /// a fresh tmux identity probe and a fresh semantic-progress read,
    /// immediately before the destructive sequence — no longer confirmed
    /// it. The reap was aborted; the slot falls back to (and is also
    /// counted in) the ordinary [`Self::genuinely_stuck`] attention.
    pub auto_reap_aborted: usize,
}

impl crate::sweep_loop::SweepOutcome for StaleWorkerSweepOutcome {
    /// Independent of `reaped`: any degraded counter alone makes the pass
    /// worth logging, so the sweep's own degradation is visible without a
    /// reap.
    fn has_activity(&self) -> bool {
        self.reaped > 0
            || self.genuinely_stuck > 0
            || self.dead > 0
            || self.terminal_probe_failed > 0
            || self.tool_condition_unknown > 0
            || self.fidelity_below_rich > 0
            || self.dead_uncorroborated > 0
    }

    fn log(&self) {
        tracing::info!(
            reaped = self.reaped,
            alive_and_working = self.alive_and_working,
            genuinely_stuck = self.genuinely_stuck,
            dead = self.dead,
            terminal_probe_failed = self.terminal_probe_failed,
            fresh_skipped = self.fresh_skipped,
            tool_in_flight_skipped = self.tool_in_flight_skipped,
            grace_skipped = self.grace_skipped,
            held_skipped = self.held_skipped,
            fidelity_exempt_skipped = self.fidelity_exempt_skipped,
            tool_condition_unknown = self.tool_condition_unknown,
            fidelity_below_rich = self.fidelity_below_rich,
            dead_uncorroborated = self.dead_uncorroborated,
            auto_reap_aborted = self.auto_reap_aborted,
            "stale-worker sweep: pass complete",
        );
    }
}

/// Shared-ownership collaborators [`spawn_loop`] clones into each pass.
/// Bundled into one struct (rather than positional `Arc` parameters)
/// to keep `spawn_loop` under clippy's argument-count lint once the
/// operator-hold registry joined the sweep's dependencies.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct StaleWorkerSweepDeps {
    pub idle_clock: Arc<dyn HostClock>,
    pub work_db: Arc<WorkDb>,
    pub live_states: Arc<LiveWorkerStateRegistry>,
    /// `None` only when tmux could not be resolved at startup. Runs with no
    /// tmux identity — remote detached workers, which never have one — take
    /// the conservative cadence-only path instead.
    pub terminal_inspector: Option<Arc<dyn WorkerTerminalInspector>>,
    pub coordinator: Arc<ExecutionCoordinator>,
    pub dispatch_events: Arc<dyn DispatchEventSink>,
    pub reaper: Arc<dyn StaleWorkerReaper>,
    pub hold_registry: Arc<HoldRegistry>,
    /// Forwarded to [`crate::dead_pid_sweep::reap_observed_worker_death`] so a
    /// tmux-confirmed dead pane can force-release its cube lease.
    pub cube_client: Arc<dyn CubeClient>,
    pub broadcaster: Arc<dyn crate::live_status_loop::LiveStatusBroadcaster>,
    pub feature_flags: Option<Arc<crate::feature_flags::FeatureFlagsStore>>,
}

/// Borrowed control collaborators for a single pass. Keeping teardown
/// controls together prevents the terminal-aware pass from growing a broad
/// positional argument list.
pub struct StaleWorkerSweepControls<'a> {
    pub reaper: &'a dyn StaleWorkerReaper,
    pub hold_registry: &'a HoldRegistry,
    pub cube_client: &'a dyn CubeClient,
}

/// The two staleness thresholds one pass classifies against. Bundled to
/// keep [`run_one_pass_with_terminal`] under clippy's argument-count lint
/// once [`DEFAULT_AUTO_REAP_THRESHOLD_SECS`] joined `stale_threshold_secs`
/// as a second, independently-configurable bar.
#[derive(Debug, Clone, Copy)]
pub struct StaleWorkerThresholds {
    /// Non-destructive attention bar — see [`DEFAULT_STALE_THRESHOLD_SECS`].
    pub stale_threshold_secs: i64,
    /// Destructive auto-reap bar — see [`DEFAULT_AUTO_REAP_THRESHOLD_SECS`]
    /// and the module doc's "two-hour token-verified auto-reap" section.
    pub auto_reap_threshold_secs: i64,
}

/// Every time window consulted by the terminal-aware stale-worker pass.
///
/// Keeping the startup grace alongside the two stale thresholds lets real
/// recovery fixtures shorten all three without widening the pass API.
#[derive(Debug, Clone, Copy)]
pub struct StaleWorkerSweepTiming {
    pub thresholds: StaleWorkerThresholds,
    pub startup_grace_secs: i64,
}

/// Resolve the effective auto-reap threshold for a sweep pass, falling back to
/// [`LEGACY_AUTO_REAP_THRESHOLD_SECS`] when `hung_wait_probe_retry_escalate` is
/// disabled.
pub(crate) fn effective_auto_reap_threshold_secs(
    auto_reap_threshold_secs: i64,
    feature_flags: Option<&crate::feature_flags::FeatureFlagsStore>,
) -> i64 {
    if feature_flags.is_none_or(|flags| flags.is_enabled("hung_wait_probe_retry_escalate")) {
        auto_reap_threshold_secs
    } else {
        LEGACY_AUTO_REAP_THRESHOLD_SECS
    }
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
/// Fires immediately on spawn so a worker that wedged before the engine
/// restarted is recovered at boot without waiting for the first interval.
pub fn spawn_loop(
    deps: StaleWorkerSweepDeps,
    interval: Duration,
    stale_threshold_secs: i64,
    auto_reap_threshold_secs: i64,
) -> tokio::task::JoinHandle<()> {
    let StaleWorkerSweepDeps {
        idle_clock: clock,
        work_db,
        live_states,
        terminal_inspector,
        coordinator,
        dispatch_events,
        reaper,
        hold_registry,
        cube_client,
        broadcaster,
        feature_flags,
    } = deps;
    boss_engine_callback_registry::with_registration_name("stale_worker_sweep", || {
        crate::sweep_loop::spawn_sweep_loop(interval, move || {
            let work_db = Arc::clone(&work_db);
            let live_states = Arc::clone(&live_states);
            let terminal_inspector = terminal_inspector.clone();
            let coordinator = Arc::clone(&coordinator);
            let dispatch_events = Arc::clone(&dispatch_events);
            let reaper = Arc::clone(&reaper);
            let hold_registry = Arc::clone(&hold_registry);
            let cube_client = Arc::clone(&cube_client);
            let broadcaster = Arc::clone(&broadcaster);
            let feature_flags = feature_flags.clone();
            let clock = Arc::clone(&clock);
            async move {
                let effective_auto_reap_threshold_secs =
                    effective_auto_reap_threshold_secs(auto_reap_threshold_secs, feature_flags.as_deref());
                let before = live_states.snapshot();
                let outcome = run_one_pass_with_policy(
                    work_db.as_ref(),
                    live_states.as_ref(),
                    terminal_inspector.as_deref(),
                    coordinator.clone(),
                    dispatch_events.as_ref(),
                    StaleWorkerSweepControls {
                        reaper: reaper.as_ref(),
                        hold_registry: hold_registry.as_ref(),
                        cube_client: cube_client.as_ref(),
                    },
                    StaleWorkerSweepPolicy {
                        idle_clock: feature_flags
                            .as_deref()
                            .is_none_or(|flags| flags.is_enabled("stale_worker_awake_idle"))
                            .then_some(clock.as_ref()),
                        timing: StaleWorkerSweepTiming {
                            thresholds: StaleWorkerThresholds {
                                stale_threshold_secs,
                                auto_reap_threshold_secs: effective_auto_reap_threshold_secs,
                            },
                            startup_grace_secs: STALE_GRACE_SECS,
                        },
                        preserve_undeclared: feature_flags
                            .as_deref()
                            .is_none_or(|flags| flags.is_enabled("run_done_stuck_run_backstop")),
                    },
                )
                .await;
                if live_states.snapshot() != before {
                    broadcaster.broadcast_live_worker_states().await;
                }
                outcome
            }
        })
    })
}

/// Test-only convenience wrapper for the cadence fallback.
#[cfg(test)]
pub async fn run_one_pass(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    reaper: &dyn StaleWorkerReaper,
    hold_registry: &HoldRegistry,
    stale_threshold_secs: i64,
) -> StaleWorkerSweepOutcome {
    run_one_pass_with_terminal(
        work_db,
        live_states,
        None,
        coordinator,
        dispatch_events,
        StaleWorkerSweepControls {
            reaper,
            hold_registry,
            // Cadence-fallback tests never take the tmux-dead arm that
            // force-releases a cube lease.
            cube_client: &crate::test_support::NoopCube,
        },
        StaleWorkerThresholds {
            stale_threshold_secs,
            // No terminal inspector on this path, so the tmux-identified
            // auto-reap branch is unreachable — this value is never
            // consulted.
            auto_reap_threshold_secs: DEFAULT_AUTO_REAP_THRESHOLD_SECS,
        },
    )
    .await
}

/// Run one stale-worker pass with optional terminal evidence. Returns a
/// summary of what happened; callers may log it.
///
/// Takes `coordinator` as `Arc` because kicking the scheduler requires
/// `Arc<ExecutionCoordinator>` — the kick path spawns a tokio task that
/// holds a reference.
pub async fn run_one_pass_with_terminal(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    terminal_inspector: Option<&dyn WorkerTerminalInspector>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    controls: StaleWorkerSweepControls<'_>,
    thresholds: StaleWorkerThresholds,
) -> StaleWorkerSweepOutcome {
    run_one_pass_with_terminal_and_grace(
        work_db,
        live_states,
        terminal_inspector,
        coordinator,
        dispatch_events,
        controls,
        StaleWorkerSweepTiming {
            thresholds,
            startup_grace_secs: STALE_GRACE_SECS,
        },
    )
    .await
}

/// Run one terminal-aware stale-worker pass with an explicit startup grace
/// window and legacy wall-clock accounting for recovery harnesses. The
/// production [`spawn_loop`] supplies the runtime awake-clock policy instead.
/// The explicit form keeps the real recovery
/// sequence testable with a short-lived fixture instead of teaching a test to
/// wait through the production minute-long spawn allowance.
pub async fn run_one_pass_with_terminal_and_grace(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    terminal_inspector: Option<&dyn WorkerTerminalInspector>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    controls: StaleWorkerSweepControls<'_>,
    timing: StaleWorkerSweepTiming,
) -> StaleWorkerSweepOutcome {
    run_one_pass_with_policy(
        work_db,
        live_states,
        terminal_inspector,
        coordinator,
        dispatch_events,
        controls,
        StaleWorkerSweepPolicy {
            idle_clock: None,
            timing,
            preserve_undeclared: true,
        },
    )
    .await
}

/// Per-pass policy keeps the emergency switch live without changing callers
/// that use the default protection for parked undeclared workers.
struct StaleWorkerSweepPolicy<'a> {
    idle_clock: Option<&'a dyn HostClock>,
    timing: StaleWorkerSweepTiming,
    preserve_undeclared: bool,
}

async fn run_one_pass_with_policy(
    work_db: &WorkDb,
    live_states: &LiveWorkerStateRegistry,
    terminal_inspector: Option<&dyn WorkerTerminalInspector>,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &dyn DispatchEventSink,
    controls: StaleWorkerSweepControls<'_>,
    policy: StaleWorkerSweepPolicy<'_>,
) -> StaleWorkerSweepOutcome {
    let StaleWorkerSweepControls {
        reaper,
        hold_registry,
        cube_client,
    } = controls;
    let StaleWorkerSweepTiming {
        thresholds:
            StaleWorkerThresholds {
                stale_threshold_secs,
                auto_reap_threshold_secs,
            },
        startup_grace_secs,
    } = policy.timing;
    let mut outcome = StaleWorkerSweepOutcome::default();
    let snapshot = live_states.snapshot();

    let now_epoch_secs: i64 = boss_engine_utils::epoch_time::now_epoch_secs();
    let grace_cutoff = now_epoch_secs - startup_grace_secs;

    for state in snapshot {
        // Operator hold (`bossctl agents hold`): checked before every
        // other guard so a held run is never reaped regardless of how
        // stale-looking it is — see `crate::hold_registry`'s "sweeps must
        // respect it" contract. Manual `bossctl agents stop`/`reap` still
        // work on a held run; only this automated sweep is exempted.
        if hold_registry.is_held(&state.run_id) {
            outcome.held_skipped += 1;
            continue;
        }

        // Look the execution up before the inspector so a terminal row
        // resolves its stale_worker attention even when the production
        // inspector returns `None` (`tmux_run_for_execution` excludes
        // terminal executions). Manual stop / finalize also resolve via
        // [`resolve_stale_worker_attention`] in `release_worker_pane`.
        let Some(execution) = crate::sweep_loop::lookup_execution_or_warn(
            work_db,
            &state.run_id,
            "stale-worker sweep: failed to look up execution; skipping slot",
        ) else {
            continue;
        };
        if execution.status.is_terminal() {
            live_states.mark_terminated(&state.run_id);
            resolve_stale_worker_attention_for_execution(work_db, &execution);
            continue;
        }

        // Completion deliberately parks undeclared runs with their live pane
        // and lease attached. Silence is expected while a human decides; it
        // must not turn that park into an orphan and another dispatch.
        if policy.preserve_undeclared && work_db.execution_run_undeclared(&state.run_id).unwrap_or(false) {
            continue;
        }

        // Progression deadlines, including adopted Spawning panes and missing
        // start stamps, are handled by the progression deadline sweep.
        if execution.kind == boss_protocol::ExecutionKind::Progression {
            continue;
        }

        // A spawn may have persisted its session identity before creating it.
        if state.activity == WorkerActivity::Spawning {
            outcome.not_working_skipped += 1;
            continue;
        }

        // Tmux is consulted for exact identity and death only — never for a
        // health verdict (see the module doc's "Two authorities" section).
        let identity = match terminal_inspector {
            Some(inspector) => match inspector.inspect(&state.run_id).await {
                Ok(Some(TerminalLiveness::Dead { session_name, evidence })) => {
                    // Tmux's death signal is authoritative on its own terms;
                    // it needs no cadence/semantic evidence. Inferred absence
                    // still requires a dead PID before the permanent fence.
                    if !inferred_death_is_confirmed(work_db, &evidence, &state.run_id, now_epoch_secs) {
                        // Surviving PID: reversible exited display, no hook fence.
                        live_states.mark_terminated_display(&state.run_id);
                        tracing::warn!(
                            execution_id = %state.run_id,
                            session_name,
                            ?evidence,
                            "stale-worker sweep: tmux inferred death without an observed exit, \
                             but durable_liveness still reports the worker pid alive; not reaping"
                        );
                        outcome.dead_uncorroborated += 1;
                        continue;
                    }
                    live_states.mark_terminated(&state.run_id);
                    outcome.dead += 1;
                    let reason = evidence.reap_reason(&session_name);
                    tracing::info!(
                        execution_id = %state.run_id,
                        session_name,
                        ?evidence,
                        reason,
                        "stale-worker sweep: tmux reports a dead worker; reconciling it",
                    );
                    if crate::dead_pid_sweep::reap_observed_worker_death(
                        work_db,
                        live_states,
                        coordinator.clone(),
                        dispatch_events,
                        cube_client,
                        &state.run_id,
                        &reason,
                    )
                    .await
                    {
                        outcome.reaped += 1;
                    }
                    continue;
                }
                Ok(Some(TerminalLiveness::Alive { session_name, .. })) => {
                    let _ = live_states.revive_from_liveness_inference(&state.run_id);
                    Some(TmuxIdentity::Live { session_name })
                }
                Ok(None) => None,
                Err(err) => {
                    // A failed probe is never proof of health or death — it
                    // degrades the evidence available for this pass. Fall
                    // through to the same semantic-staleness evaluation a
                    // live pane gets, rather than skipping the slot, so
                    // `terminal_probe_failed` is visible even when nothing
                    // is reaped.
                    tracing::warn!(
                        execution_id = %state.run_id,
                        ?err,
                        "stale-worker sweep: tmux identity probe failed; evaluating semantic evidence only",
                    );
                    outcome.terminal_probe_failed += 1;
                    Some(TmuxIdentity::ProbeUnavailable)
                }
            },
            None => None,
        };

        // Death is independent of activity; semantic staleness requires Working.
        if state.activity != WorkerActivity::Working {
            outcome.not_working_skipped += 1;
            continue;
        }

        let Some(identity) = identity else {
            // No tmux identity for this run at all (no terminal inspector
            // configured, or the run predates tmux columns) — the
            // conservative cadence-only fallback below remains this
            // population's liveness backstop.
            run_cadence_fallback(
                CadenceFallbackContext::builder()
                    .maybe_idle_clock(policy.idle_clock)
                    .work_db(work_db)
                    .live_states(live_states)
                    .coordinator(coordinator.clone())
                    .dispatch_events(dispatch_events)
                    .reaper(reaper)
                    .build(),
                SweepClocks {
                    grace_cutoff,
                    now_epoch_secs,
                    stale_threshold_secs,
                },
                &state,
                &execution,
                &mut outcome,
            )
            .await;
            continue;
        };

        let Some(started_epoch) = execution.started_epoch() else {
            outcome.grace_skipped += 1;
            continue;
        };
        if started_epoch >= grace_cutoff {
            outcome.grace_skipped += 1;
            continue;
        }

        let checkpoint = live_states.semantic_progress_for_slot(state.slot_id);
        let (tool_condition, progress_at) = match &checkpoint {
            Some(checkpoint) => (checkpoint.tool_condition, Some(checkpoint.progress_at.as_str())),
            None => (SemanticToolCondition::Unknown, None),
        };
        let fidelity = live_states.progress_fidelity_for_slot(state.slot_id);
        let started_at = iso8601_utc(started_epoch);
        let activity_at = progress_at.unwrap_or(started_at.as_str());
        let wall_verdict = classify_semantic_staleness(
            tool_condition,
            progress_at,
            &started_at,
            fidelity,
            now_epoch_secs,
            stale_threshold_secs,
        );
        // Awake idle cannot exceed wall idle, so a wall-clock Healthy slot
        // (recent progress, or a tool in flight or yielded) never needs a
        // ledger read. Wake grace, a timing error, or a reset awake total
        // would otherwise classify as Healthy and clear an open attention
        // with no evidence of progress.
        let (verdict, classification_epoch) = if matches!(wall_verdict, SemanticStaleness::Healthy) {
            (wall_verdict, now_epoch_secs)
        } else {
            let idle = idle_clock::read(work_db, policy.idle_clock, &state.run_id, activity_at, now_epoch_secs);
            if idle_clock::defers_verdict(&idle, stale_threshold_secs) {
                tracing::debug!(
                    execution_id = %state.run_id,
                    wall_idle_secs = idle.wall_idle_secs,
                    awake_idle_secs = idle.awake_idle_secs,
                    wake_grace = idle.wake_grace,
                    unknown_ms = idle.unknown_ms,
                    "stale-worker sweep: wall-clock stale but awake idle is not a verdict yet"
                );
                continue;
            }
            let classification_epoch = idle_clock::classification_epoch(activity_at, &idle);
            (
                classify_semantic_staleness(
                    tool_condition,
                    progress_at,
                    &started_at,
                    fidelity,
                    classification_epoch,
                    stale_threshold_secs,
                ),
                classification_epoch,
            )
        };

        // Health is decided purely from `verdict` (semantic evidence) — tmux
        // identity never enters the health decision. A confirmed-live
        // identity is a *precondition* for the `Stale`/degraded attentions
        // below, though: without it, Boss cannot yet name the exact session
        // to attach to or claim "this pane's identity is verified", so a
        // probe-unavailable slot always gets the probe-unavailable
        // attention (recording whatever `verdict` says) rather than
        // `genuinely_stuck` or a fidelity/tool-condition attention, however
        // stale the semantic evidence looks. "Healthy" is the one verdict
        // exempt from that downgrade: it needs no tmux corroboration to
        // resolve a stale attention, because it was never based on tmux
        // evidence in the first place.
        match (verdict, &identity) {
            (SemanticStaleness::Healthy, _) => {
                silent_healthy_log::note(&execution.id, checkpoint.as_ref(), now_epoch_secs, stale_threshold_secs);
                outcome.alive_and_working += 1;
                resolve_stale_worker_attention_for_execution(work_db, &execution);
            }
            (verdict, TmuxIdentity::ProbeUnavailable) => {
                raise_probe_unavailable_attention(
                    AttentionContext {
                        work_db,
                        dispatch_events,
                        state: &state,
                        execution: &execution,
                        stale_threshold_secs,
                    },
                    &verdict,
                )
                .await;
            }
            (SemanticStaleness::DegradedEvidence(reason), TmuxIdentity::Live { session_name }) => {
                match reason {
                    DegradedEvidenceReason::ToolConditionUnknown => outcome.tool_condition_unknown += 1,
                    DegradedEvidenceReason::FidelityBelowRich => outcome.fidelity_below_rich += 1,
                }
                raise_degraded_evidence_attention(
                    AttentionContext {
                        work_db,
                        dispatch_events,
                        state: &state,
                        execution: &execution,
                        stale_threshold_secs,
                    },
                    terminal_inspector,
                    session_name,
                    reason,
                    fidelity,
                )
                .await;
            }
            (SemanticStaleness::Stale { progress_at }, TmuxIdentity::Live { session_name }) => {
                // The same checkpoint also cleared the longer auto-reap
                // bar on this pass's initial read — attempt the
                // token-verified recheck-and-reap before falling back to
                // the ordinary (non-destructive) stuck attention.
                let cleared_auto_reap_bar = matches!(
                    classify_semantic_staleness(
                        tool_condition,
                        Some(progress_at.as_str()),
                        &started_at,
                        fidelity,
                        classification_epoch,
                        auto_reap_threshold_secs,
                    ),
                    SemanticStaleness::Stale { .. }
                );
                if cleared_auto_reap_bar {
                    let decision = attempt_auto_reap(
                        AutoReapContext::builder()
                            .maybe_idle_clock(policy.idle_clock)
                            .work_db(work_db)
                            .live_states(live_states)
                            .hold_registry(hold_registry)
                            .coordinator(coordinator.clone())
                            .dispatch_events(dispatch_events)
                            .reaper(reaper)
                            .cube_client(cube_client)
                            .terminal_inspector(
                                terminal_inspector.expect("Live identity implies an inspector produced it"),
                            )
                            .build(),
                        &state,
                        &execution,
                        &started_at,
                        auto_reap_threshold_secs,
                        now_epoch_secs,
                    )
                    .await;
                    if matches!(decision, AutoReapDecision::Reaped) {
                        outcome.reaped += 1;
                        continue;
                    }
                    outcome.auto_reap_aborted += 1;
                }
                outcome.genuinely_stuck += 1;
                raise_stuck_attention(
                    AttentionContext {
                        work_db,
                        dispatch_events,
                        state: &state,
                        execution: &execution,
                        stale_threshold_secs,
                    },
                    terminal_inspector,
                    session_name,
                    &progress_at,
                )
                .await;
            }
        }
        continue;
    }

    outcome
}

/// Tmux identity evidence available for a slot whose terminal inspector did
/// not report `Dead` — either a confirmed-live pane, or an identity probe
/// that itself failed (never proof of health or death; see the module doc).
enum TmuxIdentity {
    Live { session_name: String },
    ProbeUnavailable,
}

/// Shared collaborators for the non-destructive tmux-path attentions.
struct AttentionContext<'a> {
    work_db: &'a WorkDb,
    dispatch_events: &'a dyn DispatchEventSink,
    state: &'a boss_protocol::LiveWorkerState,
    execution: &'a boss_protocol::WorkExecution,
    stale_threshold_secs: i64,
}

/// Pass-level clocks for the cadence fallback.
struct SweepClocks {
    grace_cutoff: i64,
    now_epoch_secs: i64,
    stale_threshold_secs: i64,
}

/// Collaborators for [`run_cadence_fallback`], bundled so the function
/// stays under clippy's argument-count lint (same convention as
/// [`StaleWorkerSweepDeps`]). Pass-level clocks stay positional via
/// [`SweepClocks`].
#[derive(bon::Builder)]
struct CadenceFallbackContext<'a> {
    idle_clock: Option<&'a dyn HostClock>,
    work_db: &'a WorkDb,
    live_states: &'a LiveWorkerStateRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &'a dyn DispatchEventSink,
    reaper: &'a dyn StaleWorkerReaper,
}

fn semantic_verdict_label(verdict: &SemanticStaleness) -> &'static str {
    match verdict {
        SemanticStaleness::Healthy => "healthy",
        SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::ToolConditionUnknown) => "tool_condition_unknown",
        SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::FidelityBelowRich) => "fidelity_below_rich",
        SemanticStaleness::Stale { .. } => "genuinely_stuck",
    }
}

/// Shared tail for the two non-destructive tmux-path attentions: upsert the
/// `stale_worker` attention and emit a matching `Outcome::Skipped` dispatch
/// event, so a pass that only raised attention (no reap) is still
/// observable via structured telemetry (`details.verdict` names the case).
/// `semantic_verdict` is the underlying cadence result when `verdict` is
/// `probe_unavailable`; omitted for the other cases.
async fn upsert_attention_and_emit(
    ctx: AttentionContext<'_>,
    title: &str,
    body: &str,
    verdict: &str,
    semantic_verdict: Option<&str>,
) {
    // A review-guide execution's work item is a comparison id; raise the
    // attention against the series root task so it surfaces on the board.
    let attention_item_id = ctx.work_db.owning_work_item_id(&ctx.execution.work_item_id);
    if let Err(err) = ctx.work_db.upsert_refreshing_work_item_attention_for_execution(
        &attention_item_id,
        &ctx.execution.id,
        STALE_WORKER_ATTENTION_KIND,
        title,
        body,
    ) {
        tracing::warn!(
            execution_id = %ctx.state.run_id,
            ?err,
            "stale-worker sweep: failed to raise attention",
        );
    }
    let mut details = serde_json::json!({
        "slot_id": ctx.state.slot_id,
        "verdict": verdict,
    });
    if let Some(semantic_verdict) = semantic_verdict {
        details["semantic_verdict"] = serde_json::Value::String(semantic_verdict.to_owned());
    }
    ctx.dispatch_events
        .emit(
            DispatchEvent::new(Stage::StaleWorkerReconcile, Outcome::Skipped, &ctx.state.run_id)
                .with_work_item(&ctx.execution.work_item_id)
                .with_details(details),
        )
        .await;
}

/// Raise (or update) the `stale_worker` attention for a `Rich`-driver,
/// `Working` slot whose tool condition is durably idle and whose
/// semantic-progress checkpoint predates `stale_threshold_secs`, with a
/// confirmed-live tmux identity. Never reaps — the two-hour token-verified
/// auto-reap is a later, dependent change.
async fn raise_stuck_attention(
    ctx: AttentionContext<'_>,
    terminal_inspector: Option<&dyn WorkerTerminalInspector>,
    session_name: &str,
    progress_at: &str,
) {
    let attach_cmd = terminal_inspector
        .expect("Live identity implies an inspector produced it")
        .attach_session_command_for_run(&ctx.state.run_id, session_name);
    let body = format!(
        "Worker execution `{}` has had no driver-originated progress for more than {} seconds \
         while `Working` with its tool condition durably idle. The tmux session is still live, so Boss did not \
         reap it.\n\nLast driver event: {progress_at}\n\nSession: `{session_name}`\n\nInspect it with:\n\n```sh\n{attach_cmd}\n```",
        ctx.state.run_id, ctx.stale_threshold_secs,
    );
    upsert_attention_and_emit(
        ctx,
        "Worker appears stuck; inspection required",
        &body,
        "genuinely_stuck",
        None,
    )
    .await;
}

/// Raise (or update) the `stale_worker` attention for a tmux-identified
/// (confirmed-live) `Working` slot whose staleness cannot be judged from
/// driver evidence — durably unknown tool condition, or below-`Rich`
/// fidelity. Never destructive.
async fn raise_degraded_evidence_attention(
    ctx: AttentionContext<'_>,
    terminal_inspector: Option<&dyn WorkerTerminalInspector>,
    session_name: &str,
    reason: DegradedEvidenceReason,
    fidelity: ProgressFidelity,
) {
    let (verdict, evidence_line) = match reason {
        DegradedEvidenceReason::ToolConditionUnknown => (
            "tool_condition_unknown",
            "no driver event has ever established whether a tool is in flight for this run (tool condition \
             durably `unknown`)."
                .to_owned(),
        ),
        DegradedEvidenceReason::FidelityBelowRich => (
            "fidelity_below_rich",
            format!(
                "its driver reports {fidelity:?} progress fidelity, below the `Rich` tier local (tmux-hosted) \
                 dispatch requires for cadence-based staleness judgement."
            ),
        ),
    };
    let attach_cmd = terminal_inspector
        .expect("Live identity implies an inspector produced it")
        .attach_session_command_for_run(&ctx.state.run_id, session_name);
    let body = format!(
        "Worker execution `{}` is `Working`, but Boss cannot judge staleness for it: {evidence_line} Boss is \
         neither reaping nor assuming health while this evidence gap persists (more than {} \
         seconds).\n\nSession: `{session_name}`\n\nInspect it with:\n\n```sh\n{attach_cmd}\n```",
        ctx.state.run_id, ctx.stale_threshold_secs,
    );
    upsert_attention_and_emit(
        ctx,
        "Worker evidence degraded; staleness cannot be judged",
        &body,
        verdict,
        None,
    )
    .await;
}

/// Raise (or update) the `stale_worker` attention for a `Working` slot
/// whose tmux identity probe itself failed this pass. Never destructive,
/// and never claims `genuinely_stuck` or a fidelity/tool-condition
/// verdict: without a confirmed-live session, Boss cannot name an exact
/// identity to act on, so this attention always fires once a
/// non-`Healthy` semantic verdict persists past `stale_threshold_secs`,
/// regardless of what that verdict specifically was — it records the
/// cadence result rather than acting on it. Structured telemetry keeps
/// `"verdict": "probe_unavailable"` and adds `"semantic_verdict"` for the
/// underlying cadence result.
async fn raise_probe_unavailable_attention(ctx: AttentionContext<'_>, verdict: &SemanticStaleness) {
    let cadence_note = match verdict {
        SemanticStaleness::Healthy => unreachable!("Healthy is handled before this attention is raised"),
        SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::ToolConditionUnknown) => {
            "no driver-originated event has established a tool condition for this run either".to_owned()
        }
        SemanticStaleness::DegradedEvidence(DegradedEvidenceReason::FidelityBelowRich) => {
            "the driver's progress fidelity is also below `Rich`, so cadence judgement would not have been \
             possible even with a confirmed identity"
                .to_owned()
        }
        SemanticStaleness::Stale { progress_at } => {
            format!("driver-originated evidence alone reads as stale (last driver event: {progress_at})")
        }
    };
    let body = format!(
        "Worker execution `{}` is `Working`, but the tmux identity probe failed this pass, so Boss could not \
         confirm the session's exact process identity — {cadence_note}. This is not treated as death; automatic \
         action stays blocked until a later pass re-establishes exact identity (more than {} \
         seconds).",
        ctx.state.run_id, ctx.stale_threshold_secs,
    );
    let semantic_verdict = semantic_verdict_label(verdict);
    upsert_attention_and_emit(
        ctx,
        "Worker identity probe unavailable",
        &body,
        "probe_unavailable",
        Some(semantic_verdict),
    )
    .await;
}

/// Outcome of [`attempt_auto_reap`]'s just-in-time recheck.
enum AutoReapDecision {
    /// The recheck reconfirmed live identity and `Stale` evidence;
    /// [`execute_auto_reap`] ran to completion.
    Reaped,
    /// The recheck did not reconfirm eligibility — see the `tracing::warn!`
    /// immediately before the specific return site for why. The caller
    /// falls back to the ordinary non-destructive attention.
    Aborted,
}

/// Collaborators for [`attempt_auto_reap`] / [`execute_auto_reap`], bundled
/// (with a builder, matching [`StaleWorkerSweepDeps`]/`ReapOptions`'s
/// convention for a collaborator struct past 5 fields) so the call site
/// stays under clippy's argument-count lint.
#[derive(bon::Builder)]
struct AutoReapContext<'a> {
    idle_clock: Option<&'a dyn HostClock>,
    work_db: &'a WorkDb,
    live_states: &'a LiveWorkerStateRegistry,
    hold_registry: &'a HoldRegistry,
    coordinator: Arc<ExecutionCoordinator>,
    dispatch_events: &'a dyn DispatchEventSink,
    reaper: &'a dyn StaleWorkerReaper,
    cube_client: &'a dyn CubeClient,
    terminal_inspector: &'a dyn WorkerTerminalInspector,
}

/// Just-in-time recheck for the two-hour auto-reap, run immediately before
/// any destructive action: a fresh tmux identity probe (which re-validates
/// the spawn token as part of its own dead/alive classification — see
/// [`TmuxWorkerTerminalInspector::inspect`]) and a fresh semantic-progress
/// read, reclassified against `auto_reap_threshold_secs`. The
/// classification that got the caller here can be several `.await`s old by
/// the time it would otherwise act; this function is what makes the reap
/// "token-verified" rather than trusting that earlier snapshot. Returns
/// [`AutoReapDecision::Reaped`] only if the recheck itself still reads a
/// confirmed-live, `Stale` candidate — in which case [`execute_auto_reap`]
/// has completed successfully.
async fn attempt_auto_reap(
    ctx: AutoReapContext<'_>,
    state: &boss_protocol::LiveWorkerState,
    execution: &boss_protocol::WorkExecution,
    started_at: &str,
    auto_reap_threshold_secs: i64,
    now_epoch_secs: i64,
) -> AutoReapDecision {
    let execution_id = &state.run_id;

    let session_name = match ctx.terminal_inspector.inspect(execution_id).await {
        Ok(Some(TerminalLiveness::Alive { session_name, .. })) => session_name,
        Ok(Some(TerminalLiveness::Dead { session_name, evidence })) => {
            tracing::warn!(
                execution_id,
                session_name,
                ?evidence,
                "stale-worker sweep: auto-reap recheck found the tmux identity no longer live; \
                 aborting the reap (falling back to the non-destructive attention)",
            );
            return AutoReapDecision::Aborted;
        }
        Ok(None) => {
            tracing::warn!(
                execution_id,
                "stale-worker sweep: auto-reap recheck lost tmux identity for this run; aborting the reap",
            );
            return AutoReapDecision::Aborted;
        }
        Err(err) => {
            tracing::warn!(
                execution_id,
                ?err,
                "stale-worker sweep: auto-reap recheck's tmux identity probe failed; aborting the reap",
            );
            return AutoReapDecision::Aborted;
        }
    };

    let checkpoint = ctx.live_states.semantic_progress_for_slot(state.slot_id);
    let (tool_condition, progress_at) = match &checkpoint {
        Some(checkpoint) => (checkpoint.tool_condition, Some(checkpoint.progress_at.as_str())),
        None => (SemanticToolCondition::Unknown, None),
    };
    let fidelity = ctx.live_states.progress_fidelity_for_slot(state.slot_id);
    let now_epoch_secs = if ctx.idle_clock.is_some() {
        boss_engine_utils::epoch_time::now_epoch_secs()
    } else {
        now_epoch_secs
    };
    let activity_at = progress_at.unwrap_or(started_at);
    let wall_verdict = classify_semantic_staleness(
        tool_condition,
        progress_at,
        started_at,
        fidelity,
        now_epoch_secs,
        auto_reap_threshold_secs,
    );
    let SemanticStaleness::Stale { .. } = wall_verdict else {
        tracing::warn!(
            execution_id,
            session_name,
            verdict = semantic_verdict_label(&wall_verdict),
            "stale-worker sweep: auto-reap recheck's semantic evidence no longer reads stale; \
             aborting the reap (falling back to the non-destructive attention)",
        );
        return AutoReapDecision::Aborted;
    };
    let idle = idle_clock::read(ctx.work_db, ctx.idle_clock, execution_id, activity_at, now_epoch_secs);
    if idle_clock::defers_verdict(&idle, auto_reap_threshold_secs) {
        tracing::warn!(
            execution_id,
            session_name,
            wall_idle_secs = idle.wall_idle_secs,
            awake_idle_secs = idle.awake_idle_secs,
            wake_grace = idle.wake_grace,
            auto_reap_threshold_secs,
            "stale-worker sweep: auto-reap recheck aborted; wake grace or awake idle at or below threshold",
        );
        return AutoReapDecision::Aborted;
    }
    let verdict = classify_semantic_staleness(
        tool_condition,
        progress_at,
        started_at,
        fidelity,
        idle_clock::classification_epoch(activity_at, &idle),
        auto_reap_threshold_secs,
    );
    let SemanticStaleness::Stale { progress_at } = verdict else {
        tracing::warn!(
            execution_id,
            session_name,
            verdict = semantic_verdict_label(&verdict),
            "stale-worker sweep: auto-reap recheck's semantic evidence no longer reads stale; \
             aborting the reap (falling back to the non-destructive attention)",
        );
        return AutoReapDecision::Aborted;
    };

    if ctx.hold_registry.is_held(execution_id) {
        tracing::warn!(
            execution_id,
            "stale-worker sweep: auto-reap recheck found an operator hold; aborting the reap",
        );
        return AutoReapDecision::Aborted;
    }

    if execute_auto_reap(
        ctx,
        state,
        execution,
        AutoReapExecution {
            session_name: &session_name,
            progress_at: &progress_at,
            idle,
            auto_reap_threshold_secs,
            now_epoch_secs,
        },
    )
    .await
    {
        AutoReapDecision::Reaped
    } else {
        AutoReapDecision::Aborted
    }
}

struct AutoReapExecution<'a> {
    session_name: &'a str,
    progress_at: &'a str,
    idle: ObservedHostIdle,
    auto_reap_threshold_secs: i64,
    now_epoch_secs: i64,
}

/// Collaborators for [`recover_wedged_worker`], shared between
/// `stale_worker_sweep`'s auto-reap and `hung_wait_probe`'s failed-delivery
/// escalation.
#[derive(bon::Builder)]
pub struct WedgedWorkerRecoveryDeps<'a> {
    pub work_db: &'a WorkDb,
    pub live_states: &'a LiveWorkerStateRegistry,
    pub coordinator: Arc<ExecutionCoordinator>,
    pub reaper: &'a dyn StaleWorkerReaper,
    pub cube_client: &'a dyn CubeClient,
}

/// Reason strings and optional guardrail metadata for [`recover_wedged_worker`].
pub struct WedgedWorkerRecoveryReport<'a> {
    pub reason: &'a str,
    pub audit_message: &'a str,
    pub lease_release_reason: &'a str,
    pub reap_guardrail: Option<crate::work::StaleReapGuardrailInput>,
    pub cleanup_path: crate::work::StaleReapPath,
}

/// Stop and re-dispatch an unrecoverable/wedged worker: mark execution
/// orphaned (recording any guardrail event), resolve stale-worker attention,
/// append the `[engine-reconcile]` audit line, capture final run cost, tear
/// down driver-owned state, reap the worker pane/process tree, release the
/// live slot and pool claim (kicking the coordinator for redispatch), and
/// force-release any cube lease.
pub async fn recover_wedged_worker(
    deps: WedgedWorkerRecoveryDeps<'_>,
    state: &boss_protocol::LiveWorkerState,
    execution: &boss_protocol::WorkExecution,
    now_epoch_secs: i64,
    report: WedgedWorkerRecoveryReport<'_>,
) -> bool {
    let WedgedWorkerRecoveryDeps {
        work_db,
        live_states,
        coordinator,
        reaper,
        cube_client,
    } = deps;
    let execution_id = &state.run_id;

    let record_stop = reaper.record_worker_stop();
    let orphan_result = if record_stop {
        work_db.mark_execution_stopping(execution_id, report.reason, report.reap_guardrail)
    } else {
        match report.reap_guardrail {
            Some(reap_guardrail) => {
                work_db.mark_execution_orphaned_with_stale_reap(execution_id, report.reason, reap_guardrail)
            }
            None => work_db.mark_execution_orphaned(execution_id, report.reason),
        }
    };
    if let Err(err) = orphan_result {
        tracing::warn!(
            execution_id,
            ?err,
            "wedged worker recovery: failed to mark execution orphaned; aborting",
        );
        return false;
    }
    resolve_stale_worker_attention_for_execution(work_db, execution);
    if let Some(work_item_id) = state.work_item_id.as_deref().map(|id| work_db.owning_work_item_id(id))
        && let Err(err) =
            crate::reconcile_audit::append_reconcile_audit(work_db, &work_item_id, now_epoch_secs, report.audit_message)
    {
        tracing::warn!(
            work_item_id,
            ?err,
            "wedged worker recovery: failed to append audit line to ledger (non-fatal)",
        );
    }

    // Final cost capture & driver teardown.
    crate::run_cost::capture_final_run_cost_for_execution(
        work_db,
        execution_id,
        crate::run_cost::process_run_cost_capture(),
    )
    .await;
    crate::driver_teardown::teardown_driver_workspace(
        work_db,
        execution_id,
        execution.workspace_path.as_deref().map(std::path::Path::new),
        crate::driver_teardown::TeardownReason::StaleWorkerReconcile,
    )
    .await;

    // Token-verified / process-tree reap.
    if let StaleReapCleanupOutcome::Failed { detail } =
        crate::worker_stop::reap_recorded_worker(work_db, reaper, execution_id).await
    {
        record_stale_reap_cleanup_failure(
            work_db,
            execution_id,
            report.cleanup_path,
            crate::work::StaleReapCleanupStage::PaneTeardown,
            now_epoch_secs,
            detail,
        );
        if record_stop {
            return false;
        }
    }

    // Release engine bookkeeping immediately after pane teardown (also rescans
    // active work and kicks the coordinator for redispatch).
    crate::dead_pid_sweep::release_reaped_execution(live_states, &coordinator, state).await;

    // Lease release comes last: it is a remote RPC and must not leave an
    // await between the pane reaper's release and this guarded cleanup.
    if let Some(lease_id) = execution.cube_lease_id.as_deref() {
        let lease_outcome = crate::workspace_lease_release::release_lease_after_inferred_death(
            work_db,
            execution,
            crate::workspace_lease_release::PaneStatus::Gone,
            None,
            Some(cube_client),
            cube_client.force_release_lease(lease_id, Some(report.lease_release_reason)),
        )
        .await;
        match lease_outcome {
            crate::workspace_lease_release::LeaseReleaseOutcome::Released
            | crate::workspace_lease_release::LeaseReleaseOutcome::NoLease => {}
            crate::workspace_lease_release::LeaseReleaseOutcome::Kept { reason } => {
                record_stale_reap_cleanup_failure(
                    work_db,
                    execution_id,
                    report.cleanup_path,
                    crate::work::StaleReapCleanupStage::LeaseRelease,
                    now_epoch_secs,
                    format!("lease kept: {}", reason.label()),
                );
            }
            crate::workspace_lease_release::LeaseReleaseOutcome::CubeFailed { error } => {
                record_stale_reap_cleanup_failure(
                    work_db,
                    execution_id,
                    report.cleanup_path,
                    crate::work::StaleReapCleanupStage::LeaseRelease,
                    now_epoch_secs,
                    format!("cube release failed: {error}"),
                );
            }
        }
    }

    true
}

/// Run once [`attempt_auto_reap`]'s recheck has reconfirmed a live,
/// `Stale` candidate: delegates to [`recover_wedged_worker`] and emits the
/// `StaleWorkerReconcile` dispatch event.
async fn execute_auto_reap(
    ctx: AutoReapContext<'_>,
    state: &boss_protocol::LiveWorkerState,
    execution: &boss_protocol::WorkExecution,
    reap: AutoReapExecution<'_>,
) -> bool {
    let AutoReapExecution {
        session_name,
        progress_at,
        idle,
        auto_reap_threshold_secs,
        now_epoch_secs,
    } = reap;
    if idle.wake_grace || idle.awake_idle_secs <= auto_reap_threshold_secs {
        tracing::warn!(
            execution_id = %state.run_id,
            wall_idle_secs = idle.wall_idle_secs,
            awake_idle_secs = idle.awake_idle_secs,
            wake_grace = idle.wake_grace,
            auto_reap_threshold_secs,
            "stale-worker sweep: auto-reap execution aborted; wake grace or awake idle at or below threshold",
        );
        return false;
    }
    let awake_idle_secs = ctx.idle_clock.map(|_| idle.awake_idle_secs);
    let AutoReapContext {
        idle_clock: _,
        work_db,
        live_states,
        hold_registry: _,
        coordinator,
        dispatch_events,
        reaper,
        cube_client,
        terminal_inspector: _,
    } = ctx;
    let execution_id = &state.run_id;

    tracing::warn!(
        execution_id,
        work_item_id = %execution.work_item_id,
        slot_id = state.slot_id,
        session_name,
        progress_at,
        auto_reap_threshold_secs,
        wall_idle_secs = idle.wall_idle_secs,
        awake_idle_secs,
        "stale-worker sweep: token-verified auto-reap firing",
    );

    let reason = format!(
        "stale-worker-auto-reap: tmux session {session_name} confirmed live and idle for more than \
         {auto_reap_threshold_secs}s (last driver event: {progress_at}); worker force-reaped after a \
         token-verified recheck"
    );
    let audit_message = format!(
        "stale worker (exec {execution_id}) auto-reaped — tmux session {session_name} was confirmed \
         live but idle for more than {auto_reap_threshold_secs}s (last driver event: {progress_at}); \
         chore reset to todo for redispatch"
    );
    let reap_guardrail = crate::work::StaleReapGuardrailInput::builder()
        .reap_path(crate::work::StaleReapPath::TmuxAutoReap)
        .occurred_at(now_epoch_secs)
        .observed_at(now_epoch_secs)
        .threshold_secs(auto_reap_threshold_secs)
        .last_progress_at(progress_at)
        .session_name(session_name)
        .slot_id(state.slot_id)
        .detail(&reason)
        .build();

    if !recover_wedged_worker(
        WedgedWorkerRecoveryDeps::builder()
            .work_db(work_db)
            .live_states(live_states)
            .coordinator(coordinator)
            .reaper(reaper)
            .cube_client(cube_client)
            .build(),
        state,
        execution,
        now_epoch_secs,
        WedgedWorkerRecoveryReport {
            reason: &reason,
            audit_message: &audit_message,
            lease_release_reason: "stale-worker auto-reap: idle tmux worker",
            reap_guardrail: Some(reap_guardrail),
            cleanup_path: crate::work::StaleReapPath::TmuxAutoReap,
        },
    )
    .await
    {
        return false;
    }

    dispatch_events
        .emit(
            DispatchEvent::new(Stage::StaleWorkerReconcile, Outcome::Ok, execution_id)
                .with_work_item(&execution.work_item_id)
                .with_details(serde_json::json!({
                    "slot_id": state.slot_id,
                    "auto_reap": true,
                    "session_name": session_name,
                    "progress_at": progress_at,
                    "auto_reap_threshold_secs": auto_reap_threshold_secs,
                })),
        )
        .await;
    true
}

/// The conservative cadence-only fallback for a run with no tmux identity.
/// This population (no terminal inspector configured, or a run predating
/// tmux columns) already self-heals correctly; the tmux-evidence path
/// above is this module's classifier.
async fn run_cadence_fallback(
    ctx: CadenceFallbackContext<'_>,
    clocks: SweepClocks,
    state: &boss_protocol::LiveWorkerState,
    execution: &boss_protocol::WorkExecution,
    outcome: &mut StaleWorkerSweepOutcome,
) {
    let CadenceFallbackContext {
        idle_clock,
        work_db,
        live_states,
        coordinator,
        dispatch_events,
        reaper,
    } = ctx;
    let SweepClocks {
        grace_cutoff,
        now_epoch_secs,
        stale_threshold_secs,
    } = clocks;
    let Some(effective_threshold_secs) = live_states
        .progress_fidelity_for_slot(state.slot_id)
        .stale_threshold_secs(stale_threshold_secs)
    else {
        outcome.fidelity_exempt_skipped += 1;
        return;
    };

    // A tool in flight means the worker is legitimately busy — most
    // importantly a long foreground `bazel build`/`bazel test`,
    // which can run for many minutes with no intervening hook.
    // Reaping that would break real work; skip it and let the
    // pre-push gate's `timeout` guidance bound the wedged-tool case.
    if state.current_tool.is_some() {
        silent_healthy_log::note(
            &state.run_id,
            live_states.semantic_progress_for_slot(state.slot_id).as_ref(),
            now_epoch_secs,
            stale_threshold_secs,
        );
        outcome.tool_in_flight_skipped += 1;
        return;
    }

    // Build the staleness cutoff as a fixed-width ISO-8601 string so we
    // can compare `last_event_at < stale_cutoff` lexicographically —
    // the format is the same one the registry stamps, so byte order
    // matches chronological order and no date parsing is needed.
    let stale_cutoff = iso8601_utc(now_epoch_secs - effective_threshold_secs);

    // No hook yet at all ⇒ nothing to judge staleness against; the
    // dead-PID / grace paths cover a truly stuck spawn.
    let Some(last_event_at) = state.last_event_at.as_deref() else {
        outcome.fresh_skipped += 1;
        return;
    };

    // Newer than the threshold ⇒ healthy.
    if last_event_at >= stale_cutoff.as_str() {
        outcome.fresh_skipped += 1;
        return;
    }

    let execution_id = &state.run_id;

    // Grace-period guard: skip executions whose `started_at` is
    // within STALE_GRACE_SECS or not yet recorded.
    let Some(started_epoch) = execution.started_epoch() else {
        outcome.grace_skipped += 1;
        return;
    };
    if started_epoch >= grace_cutoff {
        outcome.grace_skipped += 1;
        return;
    }

    // Event-attribution guard (defect 1 — the false-positive cancel).
    //
    // The `last_event_at` we are about to judge MUST belong to THIS
    // execution. The live-state registry is keyed by *slot*, and a
    // slot is reused across consecutive runs; on a slot recycle the
    // events-socket / live-state association can leave a *prior run's*
    // last-event timestamp attached to the slot (the slot/exec/pane
    // identity class investigated in PR #1213). A hook timestamp that
    // predates the execution's own `started_at` cannot possibly be one
    // of its events — it is that recycled-slot artifact. Reaping on it
    // false-cancels a healthy, actively-working worker, releases its
    // lease, and lets a redispatch's `any_free` lease collide in the
    // same workspace (the incident this fix exists for). Key the
    // staleness decision to the current execution's own timeline:
    // never treat a pre-start timestamp as in-execution activity. A
    // worker whose events are genuinely flowing always stamps
    // `last_event_at` at or after `started_at`, so this can only skip
    // the mis-attributed case — a worker with flowing events is
    // un-cancellable by this path. Log loudly so the misattribution is
    // visible without ever cancelling a live worker.
    let started_iso = iso8601_utc(started_epoch);
    if last_event_at < started_iso.as_str() {
        tracing::warn!(
            execution_id,
            slot_id = state.slot_id,
            last_event_at,
            started_at = %started_iso,
            stale_threshold_secs,
            "stale-worker sweep: last_event_at predates this execution's started_at — \
             mis-attributed event from a recycled slot (cf. PR #1213); NOT reaping \
             (worker presumed healthy, staleness un-evaluable for this run)",
        );
        outcome.pre_start_event_skipped += 1;
        return;
    }

    let idle = idle_clock::read(work_db, idle_clock, execution_id, last_event_at, now_epoch_secs);
    if idle.wake_grace || idle.awake_idle_secs <= effective_threshold_secs {
        outcome.fresh_skipped += 1;
        return;
    }
    tracing::info!(
        execution_id,
        work_item_id = %execution.work_item_id,
        slot_id = state.slot_id,
        wall_idle_secs = idle.wall_idle_secs,
        awake_idle_secs = idle_clock.map(|_| idle.awake_idle_secs),
        last_event_at,
        stale_threshold_secs,
        "stale-worker sweep: worker alive but no progress past threshold; reaping execution and releasing slot",
    );

    // Mark the execution orphaned (atomically recording the stale-reap
    // guardrail event) so the DB reflects the wedge and
    // `bossctl agents transcript <exec-id>` still works.
    let reason = format!(
        "stale-worker-reconcile: no hook event since {last_event_at} (> {stale_threshold_secs}s) while working with no tool in flight; worker presumed wedged on a backgrounded/idle wait"
    );
    let reap_guardrail = crate::work::StaleReapGuardrailInput::builder()
        .reap_path(crate::work::StaleReapPath::CadenceFallback)
        .occurred_at(now_epoch_secs)
        .observed_at(now_epoch_secs)
        .threshold_secs(effective_threshold_secs)
        .last_progress_at(last_event_at)
        .slot_id(state.slot_id)
        .detail(&reason)
        .build();
    let record_stop = reaper.record_worker_stop();
    let orphan_result = if record_stop {
        work_db.mark_execution_stopping(execution_id, &reason, Some(reap_guardrail))
    } else {
        work_db.mark_execution_orphaned_with_stale_reap(execution_id, &reason, reap_guardrail)
    };
    if let Err(err) = orphan_result {
        tracing::warn!(
            execution_id,
            ?err,
            "stale-worker sweep: failed to mark execution orphaned; skipping reap",
        );
        return;
    }

    // This reap releases the pool slot and drops this slot's live-state
    // entry, so no later pass can reconcile a still-open stale_worker
    // attention for this work item — resolve it now while we still hold
    // `execution.work_item_id`.
    resolve_stale_worker_attention_for_execution(work_db, execution);

    // Reap termination path (stale-worker sweep): tear down any
    // driver-owned state outside the workspace. `mark_execution_orphaned`
    // preserves `workspace_path`, so the pre-call `execution` snapshot
    // is still current.
    crate::run_cost::capture_final_run_cost_for_execution(
        work_db,
        execution_id,
        crate::run_cost::process_run_cost_capture(),
    )
    .await;
    crate::driver_teardown::teardown_driver_workspace(
        work_db,
        execution_id,
        execution.workspace_path.as_deref().map(std::path::Path::new),
        crate::driver_teardown::TeardownReason::StaleWorkerReconcile,
    )
    .await;

    // Append [engine-reconcile] audit line to the work-item audit ledger so
    // a human inspecting the chore can see why it was reset.
    if let Some(work_item_id) = state.work_item_id.as_deref().map(|id| work_db.owning_work_item_id(id))
        && let Err(err) = crate::reconcile_audit::append_reconcile_audit(
            work_db,
            &work_item_id,
            now_epoch_secs,
            &format!(
                "stale worker (exec {execution_id}) detected — no transcript progress for > {stale_threshold_secs}s while working; chore reset to todo for redispatch"
            ),
        )
    {
        tracing::warn!(
            work_item_id,
            ?err,
            "stale-worker sweep: failed to append audit line to ledger (non-fatal)",
        );
    }

    // Reap the worker's OS process tree BEFORE the slot/lease is
    // freed (defect 2). The original sweep released the pool slot
    // without ever killing the `claude` process — so a redispatch's
    // `any_free` lease could land in the still-occupied workspace and
    // two live workers would interleave edits in one working copy.
    // Route through the same teardown `bossctl agents stop` uses
    // (`release_worker_pane`: app pane release → process-tree
    // SIGTERM/SIGKILL → pool-slot release → live-state drop), so the
    // process is dead (at minimum SIGTERM-signalled) before the kick
    // below can trigger a redispatch that re-leases the workspace.
    // This must precede any lease release; a lease freed while the
    // process lives is what turned the false cancel into a
    // workspace-sharing catastrophe.
    if let StaleReapCleanupOutcome::Failed { detail } =
        crate::worker_stop::reap_recorded_worker(work_db, reaper, execution_id).await
    {
        record_stale_reap_cleanup_failure(
            work_db,
            execution_id,
            crate::work::StaleReapPath::CadenceFallback,
            crate::work::StaleReapCleanupStage::PaneTeardown,
            now_epoch_secs,
            detail,
        );
        if record_stop {
            return;
        }
    }

    // Release the worker pool slot so the orphan sweep detects the
    // chore and creates a fresh ready execution for redispatch.
    // Use try_worker_id_for_slot so automation-pool slots (17..=24)
    // produce the "auto-worker-N" prefix and release_worker_and_kick routes to
    // the correct pool via pool_for_worker_id, while unallocated slots skip
    // pool release without panicking. Release only if this execution still owns
    // the claim, because the reaper's release may already have given the slot to
    // a new occupant; with a recording-stub reaper this is what frees the slot.
    if let Some(worker_id) = try_worker_id_for_slot(state.slot_id) {
        coordinator
            .release_worker_and_kick(&worker_id, execution_id, None)
            .await;
    }

    // Structured event for bossctl dispatch tail.
    dispatch_events
        .emit(
            DispatchEvent::new(Stage::StaleWorkerReconcile, Outcome::Ok, execution_id)
                .with_work_item(&execution.work_item_id)
                .with_details(serde_json::json!({
                    "slot_id": state.slot_id,
                    "last_event_at": last_event_at,
                    "stale_threshold_secs": stale_threshold_secs,
                })),
        )
        .await;

    outcome.reaped += 1;
}

fn record_stale_reap_cleanup_failure(
    work_db: &WorkDb,
    execution_id: &str,
    reap_path: crate::work::StaleReapPath,
    stage: crate::work::StaleReapCleanupStage,
    observed_at: i64,
    detail: String,
) {
    let input = crate::work::StaleReapCleanupFailureInput::builder()
        .execution_id(execution_id)
        .reap_path(reap_path)
        .stage(stage)
        .observed_at(observed_at)
        .detail(detail)
        .build();
    if let Err(err) = work_db.record_stale_reap_cleanup_failure(input) {
        tracing::warn!(
            execution_id,
            %reap_path,
            %stage,
            ?err,
            "stale-worker sweep: failed to persist physical cleanup failure guardrail event",
        );
    }
}

mod idle_clock;
mod silent_healthy_log;

#[cfg(test)]
#[path = "stale_worker_sweep_guardrail_tests.rs"]
mod guardrail_tests;

#[cfg(test)]
#[path = "stale_worker_sweep_tests.rs"]
mod tests;
