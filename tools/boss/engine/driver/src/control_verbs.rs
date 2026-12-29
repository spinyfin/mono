//! ControlVerbs delivery plans and ACP worker session launch descriptors.
//!
//! Declarative answers the engine asks a driver when it needs to act on a live
//! worker. The methods on [`crate::AgentDriver`] return these plans; the engine
//! owns the transport (pane RPCs, ACP controller calls, process signals). A
//! driver that has not proven a verb returns the safe/unsupported arm so the
//! worker is fire-and-forget for that verb rather than silently inheriting
//! another driver's mechanism.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_acp_worker::{AcpHostEndpoint, AcpSessionConfig};

/// How the engine should deliver a probe (inject text) into a live worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeDelivery {
    /// Write text into the worker pane as typed input via tmux `send-keys` —
    /// the interactive-TUI path used by Claude today.
    PaneText,
    /// Deliver the probe as a new `session/prompt` turn through the run's ACP
    /// worker controller. The controller's single-flight queue serializes it
    /// behind any active turn; the worker needs no terminal input at all.
    AcpPrompt,
    /// Driver does not support probing; the worker is fire-and-forget for
    /// this verb. Safe default for any driver that has not established a
    /// delivery mechanism.
    Unsupported,
}

/// How the engine should interrupt an in-flight turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptDelivery {
    /// Deliver an Esc keystroke into the tmux pane with `send-keys Escape` —
    /// Claude's interactive-TUI path today.
    PaneEsc,
    /// Send ACP `session/cancel` for the active turn. The cancelled
    /// `session/prompt` resolves with `stopReason: "cancelled"`, which the
    /// driver's progress normalizer projects to the ordinary
    /// [`TurnEndEvidence::TurnBoundarySignal`]; no terminal keystrokes and no
    /// recovery observer are involved.
    AcpCancel,
    /// Driver does not support interrupt; the in-flight turn cannot be
    /// cancelled short of a full stop/reap. Safe default.
    Unsupported,
}

/// What evidence tells the engine that an interrupted turn has actually
/// ended, so it is safe to type into the pane.
///
/// Both variants are observed through the same place — the slot's live
/// [`boss_protocol::WorkerActivity`] leaving `Working` — because every turn
/// end the engine knows about arrives as a `WorkerEvent::Stop` on the events
/// socket. What differs per driver is *what produces that event* for a
/// **cancelled** turn, and a driver that gets it wrong would have the engine
/// typing into a still-running turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEndEvidence {
    /// The interrupted turn still fires this driver's ordinary turn-boundary
    /// signal, so nothing extra is needed: Claude's Esc-cancelled turn emits
    /// its `Stop` hook, and Codex's rollout emits `turn_aborted`, which
    /// [`crate::codex`]'s progress normalizer turns into a
    /// `Stop { stop_reason: Interrupted }`.
    TurnBoundarySignal,
    /// The interrupted turn **skips** this driver's turn-boundary signal, and
    /// the engine's bounded interrupt-recovery observer
    /// ([`crate::AgentDriver::prepare_interrupt_recovery`]) is what supplies the turn
    /// end — by observing the driver's own cancellation record, or by
    /// synthesizing one when the settle window elapses. Grok is this case:
    /// a cancelled turn writes only a `turn_ended`/`cancelled` record to
    /// `events.jsonl` and never fires `Stop`.
    ///
    /// A plan declaring this is asserting that the driver also returns `Some`
    /// from `prepare_interrupt_recovery` — without it there is no path from
    /// the interrupt to an observable turn end at all, and every interrupt
    /// would time out. [`crate::registry::DriverRegistry`] refuses to
    /// register a driver whose two declarations disagree.
    RecoveryObserver,
}

/// Per-driver recipe for interrupting **one** in-flight turn and proving it
/// stopped.
///
/// This exists because interrupt semantics are not portable. How many presses
/// of which key cancel a turn, how long the TUI takes to unwind, and what
/// record proves it unwound are properties of each agent's terminal UI, and
/// assuming one driver's answer for another is how "we sent Escape" gets
/// mistaken for "the turn ended". Every field here is a driver's own measured
/// answer, and the engine executes the plan without knowing which agent it is
/// driving.
///
/// The plan describes *one* probe's worth of interrupting: optional keystroke
/// gesture per attempt, at most [`Self::max_attempts`] attempts, each attempt
/// waited out for [`Self::confirm_window`]. Once those are exhausted the
/// engine gives up loudly rather than escalating on its own — interrupting
/// discards the worker's in-flight work, so an unbounded retry loop would
/// keep destroying partial work with nothing to show for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptPlan {
    /// What one attempt sends. `None` for a non-keystroke transport such as
    /// [`InterruptDelivery::AcpCancel`], where the engine calls the ACP
    /// controller directly instead of synthesizing a tmux key.
    pub gesture: Option<InterruptGesture>,
    /// How long one attempt waits for [`Self::turn_end_evidence`] before the
    /// engine considers that attempt to have not taken.
    pub confirm_window: Duration,
    /// How many attempts before the interrupt is declared failed. Bounded by
    /// construction — see the type doc.
    pub max_attempts: u8,
    /// What proves the turn ended for this driver.
    pub turn_end_evidence: TurnEndEvidence,
}

/// The keystrokes one interrupt attempt delivers.
///
/// Split from the rest of [`InterruptPlan`] because it answers a different
/// question — *what to send* versus *how to know it worked* — and only this
/// half is transport-specific. The engine's pane transports execute this; the
/// confirmation policy around it is transport-agnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterruptGesture {
    /// tmux key name delivered to the pane (`send-keys <key>`), e.g.
    /// `"Escape"`. Named rather than a raw byte because tmux `send-keys` takes
    /// key names.
    pub key: &'static str,
    /// How many presses of [`Self::key`] make up one attempt. One is enough
    /// for every driver measured so far; the field exists because a TUI that
    /// needs a double-press (the human gesture some agents use to escape a
    /// nested mode first) must be able to say so instead of the engine
    /// hard-coding one press for everyone.
    pub presses: u8,
    /// Gap between presses inside a single attempt. Only meaningful when
    /// [`Self::presses`] > 1.
    pub press_interval: Duration,
}

impl InterruptPlan {
    /// Total time the engine may spend trying to interrupt one turn: every
    /// attempt's confirm window plus the presses inside it. Callers that need
    /// to bound their own RPC against this (the probe path answers
    /// synchronously) use it instead of re-deriving the arithmetic.
    pub fn worst_case_duration(&self) -> Duration {
        let per_attempt = self.confirm_window
            + self.gesture.map_or(Duration::ZERO, |gesture| {
                gesture.press_interval * u32::from(gesture.presses.saturating_sub(1))
            });
        per_attempt * u32::from(self.max_attempts.max(1))
    }
}

/// What the engine uses in place of a driver's own pane-input answers while
/// [`Self::flag`] is off. See [`crate::AgentDriver::pane_input_kill_switch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaneInputKillSwitch {
    /// Feature flag that must be on for the driver's own answers to apply.
    pub flag: &'static str,
    /// Stands in for [`crate::AgentDriver::mid_turn_pane_input`].
    pub mid_turn: crate::MidTurnPaneInput,
    /// Stands in for [`crate::AgentDriver::interrupt_plan`].
    pub interrupt_plan: Option<InterruptPlan>,
}

/// Per-key transport for [`send_interrupt_gesture`].
///
/// Local pane ops, Grok teardown settle, and tests each implement this so the
/// fallback key, press count, and inter-press gap live in one place.
#[async_trait]
pub trait InterruptKeySink {
    type Error;
    async fn send_interrupt_key(&mut self, key: &'static str) -> Result<(), Self::Error>;
}

/// Execute one interrupt attempt's key sequence.
///
/// Falls back to a single `Escape` when `plan` is `None`, matching
/// `bossctl agents interrupt` for a run whose driver could not be resolved.
/// Callers for which a missing plan is meaningful check first and never
/// reach here with `None`.
///
/// A failed press aborts the rest of the attempt: repeating a gesture the
/// transport just refused cannot succeed, and the caller needs that
/// transport error rather than a later press's.
pub async fn send_interrupt_gesture<S: InterruptKeySink + ?Sized>(
    plan: Option<&InterruptPlan>,
    sink: &mut S,
) -> Result<(), S::Error> {
    // A non-keystroke plan never reaches this executor; keep a single Escape
    // as the fallback for a driver whose plan could not be resolved, matching
    // the historical `bossctl agents interrupt` behaviour.
    let gesture = plan.and_then(|plan| plan.gesture);
    let key = gesture.map(|gesture| gesture.key).unwrap_or("Escape");
    let presses = gesture.map(|gesture| gesture.presses.max(1)).unwrap_or(1);
    let press_interval = gesture.map(|gesture| gesture.press_interval).unwrap_or(Duration::ZERO);
    for press in 0..presses {
        if press > 0 && !press_interval.is_zero() {
            tokio::time::sleep(press_interval).await;
        }
        sink.send_interrupt_key(key).await?;
    }
    Ok(())
}

/// How the engine should stop a worker (graceful path before process kill).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopDelivery {
    /// No graceful quit string; tear the worker down at the process level
    /// only. Claude and Codex today both use this — `agents stop` cancels
    /// the execution and reaps the pane/process without typing a quit
    /// command into the agent.
    ProcessOnly,
    /// Type `command` into the pane (as a full line), then release. A future
    /// interactive driver may use this for a graceful `/quit`-style exit
    /// before process kill.
    PaneCommand { command: &'static str },
    /// Send ACP `session/close` through the run's controller (when the agent
    /// advertised `sessionCapabilities.close`), then close the socket and
    /// reap the process group. This avoids the fixed teardown wait agents
    /// incur when their stdin is simply closed.
    AcpClose,
    /// Driver has no stop verb of its own; fall through to reap.
    Unsupported,
}

/// Runtime-agnostic description of the ACP worker session a driver launched.
///
/// A driver returns this from [`crate::AgentDriver::acp_worker_launch`] so the
/// engine can attach the session controller without knowing anything about the
/// concrete runtime (`opencode acp`, `goose acp`, ...). The concrete driver
/// owns the socket/journal/usage locations and the caller-supplied
/// [`AcpSessionConfig`] assertions (agent version, model option, session
/// title); the engine owns the connection and the worker's prompt lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AcpWorkerLaunch {
    /// `boss-agent-host` Unix socket for this worker.
    pub socket_path: PathBuf,
    /// ACP session setup the controller must perform.
    pub session_config: AcpSessionConfig,
    /// On-disk `boss-agent-host` journal, used for takeover replay and for
    /// the driver's `ProgressIngress::AgentJsonlFile` normalizer.
    pub journal_path: Option<PathBuf>,
    /// Optional per-run `usage.jsonl` sidecar recording step-finish
    /// `finish_reason` values keyed by `(session_id, message_id, part_id)`.
    /// Used to detect output-token truncation (`finish_reason == "length"`)
    /// on runtimes such as opencode whose ACP `session/prompt` result reports
    /// `stopReason: "end_turn"` even after a Bedrock `max_tokens` stop.
    pub usage_jsonl_path: Option<PathBuf>,
    /// Sidecar filename written beside `usage.jsonl` when the driver profile
    /// feeds the Bedrock throttle monitor. `None` excludes the run from
    /// throttle monitoring even when `usage_jsonl_path` is present.
    pub throttle_sidecar_file: Option<&'static str>,
    /// `boss-agent-host` pid when the driver knows it. The engine otherwise
    /// fills this from the tmux pane pid it just spawned (or the durable
    /// pane pid during restart readoption).
    pub peer_pid: Option<libc::pid_t>,
}

/// Per-run HTTP `429` retry telemetry sidecar. Runtimes that record it write
/// it into the same home directory as their `usage.jsonl`.
pub const THROTTLE_EVENTS_FILE: &str = "throttle-events.jsonl";

impl AcpWorkerLaunch {
    /// Location of the run's throttle telemetry sidecar, beside `usage.jsonl`,
    /// when the driver profile declares one. `None` for runtimes without a
    /// usage sidecar or without a declared throttle sidecar.
    pub fn throttle_events_path(&self) -> Option<PathBuf> {
        let file = self.throttle_sidecar_file?;
        Some(self.usage_jsonl_path.as_deref()?.parent()?.join(file))
    }

    /// Build the socket endpoint for `peer_pid`, preferring the pid recorded
    /// on the launch when present.
    pub fn endpoint(&self, fallback_peer_pid: libc::pid_t) -> AcpHostEndpoint {
        AcpHostEndpoint::new(self.socket_path.clone(), self.peer_pid.unwrap_or(fallback_peer_pid))
    }
}

/// How the engine should reap a worker process.
///
/// Reap is the one ControlVerbs verb that always works: every driver is a
/// process the engine can signal. The plan names the ladder so a future
/// driver with a different cleanup order can diverge without the engine
/// inventing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReapDelivery {
    /// SIGTERM, then SIGKILL on the process group after a grace window —
    /// today's universal ladder (`reap_worker_process_tree`).
    ProcessGroup,
}

/// Pre-interrupt snapshot for [`crate::AgentDriver::prepare_interrupt_recovery`] /
/// the engine's bounded interrupt-recovery observer.
///
/// Closes the cancelled-turn-boundary hazard: most drivers' interrupt
/// path still produces a normal turn boundary through the regular
/// [`crate::Capability::TurnBoundary`] channel (Claude's Esc-cancelled turn still
/// fires a `Stop` hook), but a driver whose interrupt path skips that
/// channel entirely (Grok: cancelled turns skip the `Stop` hook, see
/// the ControlVerbs design) needs the engine to watch for — or, failing
/// that, synthesize — the turn end itself.
///
/// `offset` is the byte length already on disk at snapshot time (0 if the
/// file does not exist yet), captured by [`crate::AgentDriver::prepare_interrupt_recovery`]
/// **before** the engine delivers the interrupt: a cancellation record
/// written in the race between "the key reaches the pty" and "the recovery
/// observer starts tailing" would otherwise be missed and wrongly treated
/// as evidence the interrupt never took.
#[derive(Debug, Clone)]
pub struct InterruptRecoverySnapshot {
    /// File to tail for this driver's turn-end evidence.
    pub events_path: PathBuf,
    /// Byte offset to start reading new content from.
    pub offset: u64,
    /// Session identity to stamp on the synthetic `WorkerEvent::Stop` this
    /// recovery produces — threaded through rather than re-read after the
    /// interrupt so the eventual event carries the right identity even if
    /// driver state has moved on by the time the settle window elapses.
    pub session_id: String,
    /// How long to wait for evidence before falling back to a synthesized
    /// turn end. The fallback is sanctioned and expected to fire
    /// occasionally — see [`crate::AgentDriver::prepare_interrupt_recovery`] — but
    /// must be logged distinctly from an observed one so an operator can
    /// tell the two apart.
    pub settle_window: Duration,
}
