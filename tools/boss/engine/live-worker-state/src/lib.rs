//! In-memory store of per-slot [`LiveWorkerState`] values.
//!
//! The events socket consumer feeds this; bossctl reads from it via
//! the frontend RPC; the topic broker re-publishes the full snapshot
//! whenever any slot changes so UI subscribers can push to the kanban
//! Doing icon and the pane titlebar pill in near-real-time. Hook events
//! are applied in the worker's emission order, never in the order their
//! per-connection ingress tasks happen to finish — see
//! [`LiveWorkerStateRegistry::apply_sequenced_event`].
//!
//! Keyed by slot id (the interactive pool spans slots 1..=16 and 45..=60
//! across four pages, with automation/review/progression in 17..=44 and
//! explicit main overflow in 61..=68; 69..=199 are unallocated), not
//! run id — run records finalise quickly after spawn (they model the spawn
//! act, not the worker's life). Two consecutive runs in the same slot reuse
//! the slot key.

use std::collections::HashMap;
use std::sync::Mutex;

use boss_protocol::{LiveWorkerState, WorkerActivity};

use crate::semantic_progress::{SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition};
use boss_engine_driver::ProgressFidelity;

mod backgrounded_tools;
mod declaration_activity;
mod declared_wait;
mod driver_start;
mod hook_events;
mod never_started_reap;
mod open_tools;
mod prompt_acceptance;
mod slot_lifecycle;
mod spawn_routing;
pub use declaration_activity::DeclarationActivity;
pub use driver_start::{DriverSignalKind, DriverStartExpectation, ReadoptionEvidence, UnverifiedDriverStart};
pub use hook_events::{ApplyEventOutcome, HookApplied, HookOrigin, TurnBoundary};
pub use spawn_routing::{LiveSpawnRouting, attributed_pool_label};
mod parked_activity;
pub mod semantic_progress;
mod wait_park;
pub use parked_activity::{ParkedActivityEvidence, ParkedActivitySource};
mod wait_resume;
pub use declared_wait::{DeclaredWait, DeclaredWaitIdentity, DeclaredWaitSource};
use declared_wait::{SharedWaitSource, effective_wait, reconcile_parked};
use wait_park::{WaitSnapshot, lapsed_wait_consumed, note_wait_park, observe_wait_declaration};
pub use wait_resume::WaitResumeToken;

/// Literal written when `activity` is `WaitingForInput` and no narrative exists.
pub const AWAITING_INPUT_LITERAL: &str = "awaiting input";
/// Caption written when activity is `WaitingOnWork` and no narrative exists.
pub const WAITING_ON_WORK_LITERAL: &str = "waiting on its own work";
/// Caption written when activity is `WaitOverdue`.
pub const WAIT_OVERDUE_LITERAL: &str = "wait expired — check on it";
/// Leading text of the `recovery_status` banner shown while a Bedrock worker
/// waits out an HTTP `429` retry backoff (see
/// [`LiveWorkerStateRegistry::set_bedrock_retry_status_for_run`]).
pub const BEDROCK_RETRY_STATUS_PREFIX: &str = "Retrying Bedrock 429";

/// Project state literals from the authoritative activity, preserving
/// narrative summaries. Single definition so the live-status loop and the
/// snapshot overlay cannot drift.
pub fn overlay_activity_subtitle(activity: WorkerActivity, prior: Option<&str>) -> Option<String> {
    if let Some(text) = prior
        && !text.is_empty()
        && ![AWAITING_INPUT_LITERAL, WAITING_ON_WORK_LITERAL, WAIT_OVERDUE_LITERAL].contains(&text)
    {
        return Some(text.to_owned());
    }
    match activity {
        WorkerActivity::WaitingForInput => Some(AWAITING_INPUT_LITERAL.to_owned()),
        WorkerActivity::WaitingOnWork => Some(WAITING_ON_WORK_LITERAL.to_owned()),
        WorkerActivity::WaitOverdue => Some(WAIT_OVERDUE_LITERAL.to_owned()),
        _ => None,
    }
}
pub use never_started_reap::NeverStartedReapCommit;
pub use prompt_acceptance::turn_evidence_kind;

/// The model identifier the engine uses when no `SessionStart` hook
/// has yet reported one — this is the model the launcher *asked* for,
/// surfaced so the UI can render the real model name immediately
/// instead of "Claude Unknown".
pub const DEFAULT_LAUNCH_MODEL: &str = "opus";

/// How long a slot must be stuck in `Spawning` with no hook events before
/// [`LiveWorkerStateRegistry::mark_stalled_spawns`] will promote it —
/// to `WaitingForInput` when the driver declared
/// `Capability::AwaitingInputSignal`, or to `Idle` when it did not but
/// `driver_signal_at` is already set. 30 seconds matches the dead-PID
/// grace period and gives a fresh-but-slow worker enough runway while
/// being well below the typical interactive-wait tolerance.
///
/// This threshold only ever promotes slots that already have a reported
/// `shell_pid` (see the guard in `mark_stalled_spawns`) — a slot with no
/// pid at all is a different failure class entirely, handled by
/// `crate::spawn_ack_sweep` instead. See that module's doc comment for
/// the 2026-07-03/04 false-live incident this split addresses.
pub const STALLED_SPAWN_THRESHOLD_SECS: i64 = 30;

/// How long a spawn may go without a **driver-originated** signal
/// before [`LiveWorkerStateRegistry::unverified_driver_starts`] reports
/// it as a never-started driver for
/// [`crate::spawn_ack_sweep`] to reap.
///
/// ## Why this is a separate, longer window than the two above
///
/// [`STALLED_SPAWN_THRESHOLD_SECS`] answers "has this spawn been sitting
/// in `Spawning` long enough to promote?". This one answers the strictly
/// stronger question "did the *driver binary* come up?" — the question no
/// check in Boss asked before, and the one the 2026-07-30 incident turned
/// on: a pane hosting nothing but an idle login shell reported
/// `shell_pid=92697` and satisfied every pane-level check forever.
///
/// 300s is deliberately far above any real driver startup. A healthy
/// driver's first hook (`SessionStart`) fires within seconds of exec.
/// The one historically legitimate multi-minute pre-hook wait — claude's
/// first-run folder-trust dialog, which is the entire reason
/// [`LiveWorkerStateRegistry::mark_stalled_spawns`] exists — is
/// *pre-suppressed* at provision time by
/// `boss_engine_driver::claude`'s `hasTrustDialogAccepted` seeding, so
/// no driver should ever legitimately sit pre-hook for minutes. Five
/// minutes leaves an order of magnitude of headroom over that reality
/// while still bounding the hold: before this, the hold was unbounded.
pub const DRIVER_START_GRACE_SECS: i64 = 300;

/// How long after the most recent hook a slot may keep advertising
/// `Spawning` before [`LiveWorkerStateRegistry::downgrade_stale_activity`]
/// moves it to `Idle`.
///
/// Covers the shape `mark_stalled_spawns` deliberately ignores: a slot
/// that *did* receive at least one hook (so `last_event_at` is set —
/// typically `SessionStart(Resume)` on reattach, which stamps the
/// timestamp without leaving `Spawning`) and then went quiet because
/// `events.sock` degraded. Without this timer the slot sits at
/// `activity=spawning` forever, which is a lie once an event has been
/// observed. Same 30s window as the stalled-spawn threshold so the two
/// honesty timers move in lockstep.
pub const STALE_ACTIVITY_DOWNGRADE_SECS: i64 = 30;

/// Thread-safe registry of LiveWorkerState entries, keyed by slot id.
#[derive(Default)]
pub struct LiveWorkerStateRegistry {
    /// Every live slot's complete record. One map, not several parallel
    /// ones keyed by the same `u8`: a slot's whole footprint is
    /// established by a single `insert` and torn down by a single
    /// `remove`, so no registration or release site has to remember a
    /// per-field lifecycle, and there is no failure mode where one table
    /// keeps a stale entry a sibling table already dropped.
    inner: Mutex<HashMap<u8, SlotEntry>>,
    /// Serialization locks that are independent of dispatch registry reads.
    serial: SerialLocks,
    /// Driver-hook evidence for runs whose pane is launching but whose slot
    /// entry is not registered yet, keyed by run id. Armed by
    /// [`Self::arm_pending_hooks`] before the CLI starts and drained into
    /// the slot's [`SlotMeta`] atomically by registration, so a hook that
    /// wins the race against registration is not lost. Always locked
    /// *after* `inner` when both are held.
    pending_hooks: Mutex<HashMap<String, PendingHooks>>,
    #[cfg(any(test, feature = "test-support"))]
    pub test_hooks: TestHooks,
    collaborators: Collaborators,
}

/// Optional engine services the registry reads from. Each is unset in tests
/// and tools that have no use for it.
#[derive(Default)]
struct Collaborators {
    persist_boundary: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    parked_activity: Mutex<Option<std::sync::Arc<dyn ParkedActivitySource>>>,
    persona_store: Option<std::sync::Arc<boss_work_db::WorkDb>>,
    /// Where a parked worker's own declared wait is read from; unset reads as
    /// "no wait".
    wait_source: Mutex<Option<SharedWaitSource>>,
}

#[derive(Default)]
struct SerialLocks {
    /// Serializes lifecycle mutations.
    lifecycle: Mutex<()>,
    /// Serializes semantic-checkpoint capture-and-persist so an older
    /// dispatch cannot overwrite a newer one. Never held together with
    /// `inner` across a database call: `inner` is taken only briefly to
    /// capture, and the lock order is `persist` -> database connection.
    persist: Mutex<()>,
}

/// Test-only synchronization points for lifecycle/persona race tests.
#[cfg(any(test, feature = "test-support"))]
#[derive(Default)]
pub struct TestHooks {
    pub persona_boundary: Mutex<Option<Box<dyn Fn() + Send>>>,
    pub lifecycle_waiter: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    /// Signalled once `with_semantic_progress` has taken the persistence lock
    /// and captured its checkpoint, immediately before `consume` runs.
    pub persist_boundary: Mutex<Option<std::sync::mpsc::Sender<()>>>,
}

/// Hook evidence buffered for a run before its slot entry exists.
#[derive(Default)]
struct PendingHooks {
    driver_signal_at: Option<i64>,
    /// See `SlotMeta::prompt_accepted_at`.
    prompt_accepted_at: Option<i64>,
    /// First driver hook event kind seen before the slot was registered.
    /// Buffered here while the run is armed, then transferred into
    /// `SlotMeta::first_hook_event` (and removed from this buffer) at
    /// registration. First-write-wins; diagnostic-only.
    first_hook_event: Option<String>,
}

/// One slot's full record: the wire-format state the app and `bossctl`
/// render, plus the engine-side bookkeeping only the sweeps read.
struct SlotEntry {
    state: LiveWorkerState,
    meta: SlotMeta,
}

/// Per-slot engine-side bookkeeping.
///
/// Deliberately kept out of [`LiveWorkerState`]: that struct is the wire
/// format the app/bossctl consume, and none of these values has a UI
/// consumer — only the sweeps'.
///
/// Builder-constructed per the repo's convention for structs past five
/// fields. Only `spawned_at` and `awaiting_input_capable` are decided by
/// the caller; the rest start at the one value a fresh entry can honestly
/// hold (`bon` defaults `Option` fields to `None` on its own), so the
/// construction site states exactly what it knows and nothing else.
#[derive(Clone, Copy)]
struct NotificationRepair {
    notification_seq: u64,
    stop_seq: u64,
}

#[derive(bon::Builder)]
struct SlotMeta {
    #[builder(required, default = None)]
    parked_activity: Option<ParkedActivityEvidence>,
    #[builder(default)]
    open_tools: open_tools::OpenTools,
    /// Last hook/driver activity other than Stop. A Stop makes delivery safe;
    /// it must not erase the quiet stretch that led to that boundary.
    #[builder(required, default = None)]
    declaration_activity_at: Option<String>,
    /// Confirmed process/session death fences buffered transcript events until
    /// same-run re-adoption or a later `Alive` inspection restores the slot.
    /// Ordinary buffered hooks never clear this flag.
    #[builder(default)]
    observed_dead: bool,
    /// Set when the engine itself (not a driver `SessionEnd`) marked the slot
    /// `Terminated` from liveness evidence. Only such terminations may be
    /// revived by an `Alive` inspection; a hook-derived `Terminated` belongs
    /// to the hook stream. Cleared when a hook restores activity or ends the session.
    #[builder(default)]
    inferred_terminated: bool,
    /// Activity before the first engine termination, retained across repeated checks.
    activity_before_termination: Option<WorkerActivity>,
    /// Selects the next-response deadline independently of the nudge watermark.
    #[builder(default = false)]
    tool_completed_since_prompt: bool,
    /// Set when a `Notification` hook arrives, cleared on the next `Stop`.
    /// Lets us turn a `Stop` into `WaitingForInput` rather than `Idle`
    /// when claude is paused on a permission prompt.
    #[builder(default = false)]
    notification_pending: bool,
    /// Ingress sequence of the `Notification` behind `notification_pending`,
    /// so a clearing hook that arrives late but was emitted after it can
    /// still consume it.
    notification_pending_seq: Option<u64>,
    /// A late `Notification` that repaired the slot from `Idle` to
    /// `WaitingForInput` on the strength of the `Stop` at `stop_seq`. A
    /// clearing hook emitted between the two proves that `Stop` did not
    /// consume the notification, and undoes the repair.
    notification_repair: Option<NotificationRepair>,
    /// The pending notification is one that blocks on a person (a permission
    /// prompt, an elicitation) rather than the driver's idle prompt. Only a
    /// blocking prompt keeps a worker in `WaitingForInput` while it has a
    /// live declared wait — see [`declared_wait`].
    #[builder(default = false)]
    blocking_prompt_pending: bool,
    /// Provider call id of the newest open main-session call when a blocking
    /// prompt notification arrived, if known.
    blocking_prompt_call_id: Option<String>,
    /// Epoch-seconds timestamp recorded when `register_spawn` creates the
    /// entry. Used by `mark_stalled_spawns` to detect workers that have
    /// been stuck in `Spawning` without any hook event (the initial
    /// directory-trust prompt fires before `SessionStart`, so the normal
    /// `Notification`→`WaitingForInput` path is never triggered for it),
    /// and by `unverified_driver_starts` to age a spawn against
    /// [`DRIVER_START_GRACE_SECS`].
    spawned_at: i64,
    /// [`ProgressFidelity`] tier declared by the driver running this slot,
    /// set by [`LiveWorkerStateRegistry::set_progress_fidelity`] after
    /// spawn. Consulted by `crate::stale_worker_sweep` to decide whether —
    /// and at what threshold — cadence-based staleness applies to this
    /// slot. `None` (never declared) reads as [`ProgressFidelity::Rich`]
    /// — today's only driver (Claude) and every existing call site that
    /// never sets this explicitly, so the default preserves current
    /// behaviour unchanged.
    ///
    /// In-memory only, and not persisted or rehydrated anywhere: if the
    /// engine restarts while a worker is alive, the registry starts empty
    /// and the slot re-defaults to `Rich` until the driver re-declares
    /// (which today only happens at spawn, not on rehydrate). For a
    /// `Coarse`- or `Minimal`-tier driver this silently re-enables
    /// cadence-based staleness judgement for a slot the exemption was
    /// meant to protect — a live worker mid-turn with no per-tool event
    /// can then be swept as stale. No-op today (Claude is `Rich`), but a
    /// real gap for the first non-`Rich` driver.
    progress_fidelity: Option<ProgressFidelity>,
    /// Does this run's driver declare `Capability::AwaitingInputSignal`?
    /// Gates whether `apply_event` trusts a `WorkerEvent::Notification` as
    /// a genuine "worker is blocked on human input" signal.
    ///
    /// Seeded `true` by `register_spawn` (Claude is the only driver in
    /// production today, and it provides the capability), so the ~30
    /// existing test call sites keep working unchanged. Production spawn
    /// sites that resolve a real driver call
    /// `register_spawn_with_capabilities` instead, passing the resolved
    /// value directly so it can never be left at the default by a
    /// forgotten follow-up call — see that method's doc for why the honest
    /// default on absence is "never fake it", not a lower-fidelity guess.
    awaiting_input_capable: bool,
    /// See [`LiveSpawnRouting::restores_backgrounded_yields`].
    #[builder(default = false)]
    restores_backgrounded_yields: bool,
    /// Epoch-seconds timestamp of the first **driver-originated** signal
    /// observed for the slot's current run — the moment Boss gained
    /// positive evidence that the driver binary itself is running.
    ///
    /// ## Why this is not `LiveWorkerState::last_event_at`
    ///
    /// `last_event_at` is a *display* timestamp and is written by paths
    /// that are not the driver: [`LiveWorkerStateRegistry::mark_stalled_spawns`]
    /// synthesizes one when it promotes a slot out of `Spawning`, and
    /// [`LiveWorkerStateRegistry::mark_errored`] stamps one on an
    /// engine-side verdict. Treating it as proof of driver start would
    /// let the engine's own guesses vouch for a driver that never ran.
    /// This field is written by [`LiveWorkerStateRegistry::record_driver_signal`]
    /// from two call sites in the hook ingress — a real worker hook, and
    /// receipt of a `transcript_path` — and from the AgentJsonlFile ingress
    /// (`WorkerEventSink::record_driver_attach`: discovery-time file
    /// progress or attachment). There is also a non-hook-originated
    /// writer: [`crate::spawn_ack_sweep::reap_never_started_spawn`]'s
    /// liveness veto, which records a transcript found on disk as
    /// [`DriverSignalKind::CorrelatedTranscript`] or
    /// [`DriverSignalKind::CorrelatedTranscriptUnattachable`] before
    /// refusing a vetoable reap. That write is still driver-originated in
    /// the sense this field exists to protect — only the driver itself can
    /// have produced the transcript the veto found — it just arrives via a
    /// filesystem probe instead of the hook socket. It is additionally
    /// restored (not fabricated) by
    /// [`LiveWorkerStateRegistry::seed_semantic_progress`] from a durable
    /// checkpoint on re-adoption, carrying forward proof this same field
    /// already held before an engine restart. Every writer is either a
    /// direct driver-originated signal or a restoration of one, so "has
    /// this driver started?" still has a single, unforgeable answer.
    ///
    /// Note what is deliberately absent: `shell_pid`. A reported
    /// tmux pane pid (`#{pane_pid}`) identifies the pane process, which
    /// may still be the shell if the driver was never exec'd. It is zero
    /// for remote workers or before registration. Every check that treated a positive
    /// pid as evidence of a working worker is what the 2026-07-30
    /// incident walked through untouched.
    driver_signal_at: Option<i64>,
    /// Epoch seconds of the first event only a turn can produce: proof the
    /// driver accepted its prompt, which `driver_signal_at` is not. Written
    /// only by [`LiveWorkerStateRegistry::record_turn_evidence`].
    prompt_accepted_at: Option<i64>,
    /// Event kind of the first driver hook received for this registration's
    /// run. Diagnostic-only (it appears in spawn-confirmation failure logs):
    /// first-write-wins, keyed by `run_id`, and reset whenever the slot is
    /// re-registered. It is independent of `driver_signal_at` and plays no
    /// part in reap fencing — never use it as proof the driver started.
    first_hook_event: Option<String>,
    /// Whether this registration is a newly spawned pane or an adopted
    /// existing worker. [`DriverStartExpectation::Readopted`] still subjects
    /// the slot to the driver-start timeout
    /// ([`LiveWorkerStateRegistry::unverified_driver_starts`]); it changes
    /// the pid-less tmux-invariant diagnostic and starts a fresh grace
    /// window from this registration. See [`DriverStartExpectation`].
    #[builder(default = DriverStartExpectation::EngineSpawned)]
    driver_start_expectation: DriverStartExpectation,
    /// Last **driver-originated** progress time, stamped only by
    /// [`LiveWorkerStateRegistry::apply_event`] (and restored from the
    /// durable checkpoint on tmux re-adoption). Never written by
    /// [`Self::mark_stalled_spawns`] or [`Self::mark_errored`].
    semantic_progress_at: Option<String>,
    /// Tri-state tool condition established by driver events. Defaults to
    /// [`SemanticToolCondition::Unknown`]; unknown is never coerced to idle.
    #[builder(default = SemanticToolCondition::Unknown)]
    semantic_tool_condition: SemanticToolCondition,
    /// Tri-state turn condition established by driver events — the durable
    /// shadow of `activity`'s turn gate (`Working` until a `Stop`). Defaults
    /// to [`SemanticTurnCondition::Unknown`]; unknown is never coerced to
    /// ended. Restored by [`LiveWorkerStateRegistry::seed_semantic_progress`]
    /// and the reason a re-adopted mid-turn worker seeds as `Working` even
    /// though its tool condition reads idle.
    #[builder(default = SemanticTurnCondition::Unknown)]
    semantic_turn_condition: SemanticTurnCondition,
    /// Consecutive [`crate::transcript_liveness::TranscriptLiveness::Undeterminable`]
    /// reap outcomes recorded for this slot's current run by
    /// [`crate::spawn_ack_sweep::reap_never_started_spawn`]. Reset only by a
    /// fresh registration (a new spawn or readoption creates a new
    /// [`SlotEntry`] from scratch) — there is deliberately no "clear on a
    /// confirmed Absent/Present" path, since either of those returns before
    /// this counter is ever consulted.
    #[builder(default)]
    undeterminable_liveness_passes: u32,
    /// Accept-order sequence of the newest hook event applied to this slot
    /// through [`LiveWorkerStateRegistry::apply_sequenced_event`]. `None`
    /// until the first sequenced event lands, and for slots fed only by
    /// unsequenced ingress (the Codex stdout reader, engine-synthesized
    /// events). A sequenced event numbered below this value was emitted by
    /// the worker *before* the state the slot already shows, so applying it
    /// would rewind the slot — it is refused instead; see that method.
    last_applied_ingress_seq: Option<u64>,
    /// The turn boundary (`Stop`) the worker is currently parked behind and
    /// has not yet resumed from. Set by a `Stop`, taken by the next
    /// main-session `UserPromptSubmit`/`PreToolUse`/`PostToolUse` — see
    /// [`TurnBoundary`]. Deliberately not derived from the slot's activity:
    /// a permission-prompt `Notification` also leaves `Working`, but it is
    /// not a turn boundary and the tool that follows it is not a resume.
    open_turn_boundary: Option<TurnBoundary>,
    /// Sequence of the newest main-session `UserPromptSubmit`/`PreToolUse`/
    /// `PostToolUse` applied. A `Stop` numbered below it was followed by a
    /// resumed turn even though the `Stop` itself arrives late.
    last_main_activity_seq: Option<u64>,
    /// Sequence of the newest `Stop` applied (it consumed any pending
    /// `Notification`).
    last_stop_seq: Option<u64>,
    /// Set when the slot last parked on a Live or Lapsed declared wait.
    #[builder(default = false)]
    parked_on_declared_wait: bool,
    /// Set when main-session turn activity has been applied after
    /// [`Self::parked_on_declared_wait`]. A lapsed wait is overdue only for
    /// the park it applied to; after a resume it reads as no wait.
    #[builder(default = false)]
    resumed_after_wait_park: bool,
    /// The wait [`Self::parked_on_declared_wait`] / [`Self::resumed_after_wait_park`]
    /// refer to. A later declaration resets those flags so they cannot
    /// suppress a new wait's overdue state.
    parked_wait: Option<declared_wait::DeclaredWaitIdentity>,
    /// Ingress sequence of the `Stop` that opened [`Self::parked_wait`].
    /// Tool hooks from the declaring turn sit at or below this value and
    /// are not a resume; only main-session activity numbered above it is.
    wait_park_seq: Option<u64>,
    /// Ordered clearing events retained for this slot lifetime so a late
    /// notification is attributed to its first consumer, not the newest one.
    #[builder(default)]
    pending_clear_seqs: std::collections::BTreeSet<u64>,
    /// Whether [`crate::spawn_ack_sweep::raise_liveness_undeterminable_attention`]
    /// has already fired for this slot's current run. Guards against raising
    /// the same attention item again on every subsequent pass once the
    /// threshold has been crossed.
    #[builder(default = false)]
    undeterminable_attention_raised: bool,
    /// Set atomically with [`LiveWorkerStateRegistry::confirm_never_started_reap`]
    /// when a never-started reap commits. [`LiveWorkerStateRegistry::record_driver_signal`]
    /// refuses to accept new evidence once this is set, so a hook that loses
    /// the mutex to the reap is not recorded as proof that would contradict
    /// an orphan already in flight.
    #[builder(default = false)]
    reap_committed: bool,
}

impl LiveWorkerStateRegistry {
    pub fn tool_completed_since_prompt(&self, slot_id: u8) -> bool {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&slot_id)
            .is_some_and(|entry| entry.meta.tool_completed_since_prompt)
    }

    /// Use durable persona leases for every production registration/release path.
    pub fn with_work_db(work_db: std::sync::Arc<boss_work_db::WorkDb>) -> Self {
        Self {
            collaborators: Collaborators {
                persona_store: Some(work_db),
                ..Collaborators::default()
            },
            ..Self::default()
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Restore a durable semantic-progress checkpoint onto a freshly
    /// re-adopted slot.
    ///
    /// No-ops when the slot already has a display `last_event_at`: that means
    /// this process has observed the worker (or retained its live state), so
    /// the in-memory fields are newer than the checkpoint. Never writes
    /// `last_event_at` — that field is also stamped by engine inference, and
    /// seeding it would let `downgrade_stale_activity` coerce unknown
    /// (`Spawning`) to idle once the restored stamp ages. The checkpoint is
    /// itself durable proof of a driver-originated event, so it also restores
    /// `driver_signal_at` — carrying the driver-start proof across an engine
    /// restart without treating shell liveness as proof.
    pub fn seed_semantic_progress(&self, slot_id: u8, checkpoint: &SemanticProgressCheckpoint) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(entry) = guard.get_mut(&slot_id) else {
            return;
        };
        if entry.meta.driver_signal_at.is_none() {
            // `progress_at` is written only at worker-event ingress. Prefer
            // its original timestamp, but retain the proof even if a legacy
            // row carries an unparsable timestamp.
            entry.meta.driver_signal_at = Some(
                boss_engine_utils::iso8601::parse_iso8601_to_epoch(&checkpoint.progress_at)
                    .unwrap_or_else(boss_engine_utils::epoch_time::now_epoch_secs),
            );
        }
        if entry.state.last_event_at.is_some() {
            return;
        }
        entry.meta.semantic_progress_at = Some(checkpoint.progress_at.clone());
        entry.meta.semantic_tool_condition = checkpoint.tool_condition;
        entry.meta.semantic_turn_condition = checkpoint.turn_condition;
        if checkpoint.tool_condition == crate::semantic_progress::SemanticToolCondition::InFlight {
            entry.meta.open_tools.mark_restored_in_flight();
        } else if checkpoint.tool_condition == crate::semantic_progress::SemanticToolCondition::Yielded
            && entry.meta.restores_backgrounded_yields
        {
            entry.meta.open_tools.mark_restored_yielded();
        }
        entry.meta.declaration_activity_at = Some(checkpoint.progress_at.clone());
        // The turn condition, not the tool condition, decides busy vs idle:
        // the tool condition is `Idle` while thinking between completed tools.
        // Codex background commands are `InFlight` during blocking polls and
        // `Yielded` after a poll returns control to the model. The
        // turn condition is persisted from the reducer's own turn gate, so
        // `InTurn` holds from the first turn activity until a `Stop`.
        match activity_from_semantic(checkpoint.turn_condition, checkpoint.tool_condition) {
            Some(activity) => entry.state.activity = activity,
            None => {
                // No turn evidence. A balanced last tool boundary does not
                // say the turn ended (the worker may be thinking or waiting
                // on a background command), so no turn boundary is inferred
                // from it: the slot stays unknown (`Spawning`) until the
                // next driver event establishes the turn state. Rows
                // written before the turn column existed are in this state
                // once, at upgrade. Unknown must never be coerced to idle.
            }
        }
    }

    /// The durable semantic-progress checkpoint currently held for `slot_id`,
    /// or `None` if no driver-originated event has been recorded (and none
    /// was restored on re-adoption).
    pub fn semantic_progress_for_slot(&self, slot_id: u8) -> Option<SemanticProgressCheckpoint> {
        self.capture_semantic_progress(slot_id, None)
    }

    /// Clone the slot's checkpoint under one brief registry lock. With
    /// `expect_run_id`, a slot that now belongs to a different run (released
    /// and re-leased since the caller applied its event) yields `None`
    /// rather than the new occupant's state.
    fn capture_semantic_progress(
        &self,
        slot_id: u8,
        expect_run_id: Option<&str>,
    ) -> Option<SemanticProgressCheckpoint> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard.get(&slot_id).and_then(|entry| {
            if expect_run_id.is_some_and(|run_id| entry.state.run_id != run_id) {
                return None;
            }
            Some(SemanticProgressCheckpoint {
                progress_at: entry.meta.semantic_progress_at.clone()?,
                tool_condition: entry.meta.semantic_tool_condition,
                turn_condition: entry.meta.semantic_turn_condition,
            })
        })
    }

    /// Capture the latest checkpoint and run `consume` (which persists it)
    /// under a dedicated persistence lock, so writes are ordered by capture
    /// and an older dispatch always writes the latest state. The registry
    /// mutex is released before `consume` runs: `consume` may take the
    /// database connection, whose holders (dispatch's live-run check) in
    /// turn take the registry mutex. Do not re-enter this method from
    /// `consume`.
    ///
    /// The checkpoint is captured only while `slot_id` still belongs to
    /// `run_id`; otherwise `consume` sees `None` so one run's state is never
    /// written to another run's row.
    pub fn with_semantic_progress<R>(
        &self,
        slot_id: u8,
        run_id: &str,
        consume: impl FnOnce(Option<SemanticProgressCheckpoint>) -> R,
    ) -> R {
        let _persist = self.serial.persist.lock().unwrap_or_else(|e| e.into_inner());
        let checkpoint = self.capture_semantic_progress(slot_id, Some(run_id));
        let boundary = self.collaborators.persist_boundary.lock().unwrap().take();
        #[cfg(any(test, feature = "test-support"))]
        let boundary = boundary.or_else(|| self.test_hooks.persist_boundary.lock().unwrap().take());
        if let Some(boundary) = boundary {
            let _ = boundary.send(());
        }
        consume(checkpoint)
    }

    /// Arm the once-only notification after checkpoint capture, before persistence.
    #[doc(hidden)]
    pub fn __fixture_set_persist_boundary(&self, sender: std::sync::mpsc::Sender<()>) {
        *self.collaborators.persist_boundary.lock().unwrap() = Some(sender);
    }

    /// Declare the [`ProgressFidelity`] tier for `slot_id`'s driver. The
    /// spawn flow calls this right after `register_spawn` with the
    /// resolved driver's `progress_fidelity()`. Slots this is never called
    /// for (e.g. most tests) default to [`ProgressFidelity::Rich`] via
    /// [`Self::progress_fidelity_for_slot`].
    ///
    /// A no-op for a slot with no live entry, mirroring the other per-slot
    /// setters: the tier belongs to the occupant, so there is nothing to
    /// declare it against.
    pub fn set_progress_fidelity(&self, slot_id: u8, fidelity: ProgressFidelity) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.meta.progress_fidelity = Some(fidelity);
        }
    }

    /// The declared [`ProgressFidelity`] tier for `slot_id`, or
    /// [`ProgressFidelity::Rich`] if never declared. Read by
    /// `crate::stale_worker_sweep`.
    pub fn progress_fidelity_for_slot(&self, slot_id: u8) -> ProgressFidelity {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .get(&slot_id)
            .and_then(|entry| entry.meta.progress_fidelity)
            .unwrap_or(ProgressFidelity::Rich)
    }

    /// Record whether the driver spawned into `slot_id` declares
    /// `Capability::AwaitingInputSignal`. `register_spawn` seeds every
    /// slot `true` (Claude's historical behaviour); a caller that resolves
    /// a driver without the capability calls this with `false` so
    /// `apply_event` stops trusting a `WorkerEvent::Notification` for this
    /// slot as an "awaiting human input" signal.
    ///
    /// Deliberately does not attempt to re-derive `WaitingForInput` from a
    /// lower-fidelity channel when set to `false` — per the agent-driver
    /// design's absence policy for this capability (Degrade, not
    /// Synthesize), a driver that can't know this state must not have
    /// Boss guess it. `apply_event` honours that by leaving activity
    /// untouched on a `Notification` it doesn't trust, so the worker
    /// reads as `Working`/`Idle` rather than a fabricated
    /// `WaitingForInput`.
    ///
    /// A no-op (silently ignored, no entry created) if the slot has no
    /// live entry — mirrors the benign-drop behaviour of the other
    /// per-slot setters when a hook or wiring call races spawn/release.
    /// Whether `slot_id`'s driver can signal "awaiting input", the flag that
    /// gates the `WaitingForInput` promotion in `derive_activity` and
    /// `mark_stalled_spawns`.
    ///
    /// Defaults to `true` for a slot with no recorded answer, matching the
    /// gates themselves — an unregistered slot must not silently lose the
    /// promotion. Read side of [`Self::set_awaiting_input_capable`] and of the
    /// `awaiting_input_capable` argument to
    /// [`Self::register_spawn_with_capabilities`], so a registration site's
    /// derivation is assertable rather than only observable through the
    /// activity it later produces.
    pub fn awaiting_input_capable(&self, slot_id: u8) -> bool {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&slot_id)
            .map(|entry| entry.meta.awaiting_input_capable)
            .unwrap_or(true)
    }

    pub fn set_awaiting_input_capable(&self, slot_id: u8, capable: bool) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.meta.awaiting_input_capable = capable;
        }
    }

    /// Snapshot of every entry. Used by the frontend RPC handler and
    /// by the topic publisher.
    pub fn snapshot(&self) -> Vec<LiveWorkerState> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        let mut out: Vec<LiveWorkerState> = guard
            .values()
            .map(|entry| {
                let mut state = entry.state.clone();
                state.live_status = overlay_activity_subtitle(state.activity, state.live_status.as_deref());
                state
            })
            .collect();
        out.sort_by_key(|s| s.slot_id);
        out
    }

    /// Test-only pid seeder. Production stamps `shell_pid` at registration
    /// via [`Self::register_spawn_with_capabilities`]; this remains for
    /// tests that seed or mutate a pid without the full spawn flow.
    /// Returns the slot id if the entry was found and updated, or `None`
    /// if no live slot matches.
    #[doc(hidden)]
    pub fn __fixture_update_shell_pid(&self, run_id: &str, shell_pid: i32) -> Option<u8> {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        for entry in guard.values_mut() {
            if entry.state.run_id == run_id {
                let slot_id = entry.state.slot_id;
                entry.state.shell_pid = shell_pid;
                return Some(slot_id);
            }
        }
        None
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn update_shell_pid(&self, run_id: &str, shell_pid: i32) -> Option<u8> {
        self.__fixture_update_shell_pid(run_id, shell_pid)
    }

    /// Stamp (or clear) the bound work item's PR URL on the live slot
    /// for `run_id`. Called when a `cube pr create` / `gh pr create`
    /// URL is verified against this execution's branch, so the Agents
    /// pane header can show the PR while the worker is still running.
    /// Returns `true` iff the stored value changed.
    pub fn set_pr_url_for_run(&self, run_id: &str, pr_url: Option<String>) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        for entry in guard.values_mut() {
            if entry.state.run_id == run_id {
                if entry.state.pr_url == pr_url {
                    return false;
                }
                entry.state.pr_url = pr_url;
                return true;
            }
        }
        false
    }

    /// Set the `held` flag for the slot that owns `run_id`. Walks the
    /// registry for a matching `run_id` and writes the flag in place.
    /// Returns the slot id if the entry was found and updated, or `None`
    /// if no live slot matches. Called by the `HoldRun`/`ReleaseHoldRun`
    /// RPC handlers so `bossctl agents list`/`status` reflect an operator
    /// hold immediately, without waiting for the next hook event.
    pub fn set_held(&self, run_id: &str, held: bool) -> Option<u8> {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        for entry in guard.values_mut() {
            if entry.state.run_id == run_id {
                let slot_id = entry.state.slot_id;
                entry.state.held = held;
                return Some(slot_id);
            }
        }
        None
    }

    /// Record the outcome of the engine's latest attempt to attach
    /// `run_id`'s viewer to the app: `Some(reason)` after a failed
    /// attempt, `None` once an attach succeeds. Keyed by run id because
    /// every attach site (spawn, registration re-attach, the app's own
    /// `RequestWorkerPaneAttach`) addresses the worker by run, not slot.
    /// Returns `true` iff the stored value changed, so callers broadcast
    /// only on a real transition. A run the registry does not know is a
    /// no-op: there is no live worker whose card could show the reason.
    pub fn set_viewer_attach_error(&self, run_id: &str, error: Option<String>) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        for entry in guard.values_mut() {
            if entry.state.run_id == run_id {
                if entry.state.viewer_attach_error == error {
                    return false;
                }
                entry.state.viewer_attach_error = error;
                return true;
            }
        }
        false
    }

    /// Keep a retained worker addressable without claiming a released roster name.
    pub fn forget_persona_name(&self, run_id: &str) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        for entry in guard.values_mut().filter(|entry| entry.state.run_id == run_id) {
            entry.state.name = boss_protocol::placeholder_worker_name(run_id);
        }
    }

    /// Look up the state for one slot.
    pub fn get(&self, slot_id: u8) -> Option<LiveWorkerState> {
        self.inner
            .lock()
            .expect("registry mutex poisoned")
            .get(&slot_id)
            .map(|entry| entry.state.clone())
    }

    /// Return the `run_id` of the non-terminal slot currently working on
    /// `work_item_id`, or `None` if no such slot exists. Used by the
    /// chore-update notification path to locate the worker that needs to
    /// hear about an in-flight spec change.
    pub fn run_id_for_work_item(&self, work_item_id: &str) -> Option<String> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .values()
            .map(|entry| &entry.state)
            .find(|state| !state.activity.is_terminal() && state.work_item_id.as_deref() == Some(work_item_id))
            .map(|state| state.run_id.clone())
    }

    /// Return the current `shell_pid` for the non-terminal slot running
    /// `run_id`, or `None` if no such slot exists or its pid is unset
    /// (`0`, the not-yet-plumbed-back sentinel — see
    /// [`boss_protocol::LiveWorkerState::shell_pid`]). Used by
    /// [`crate::background_children::RegistryBackgroundActivityProbe`] to
    /// resolve a Stop-boundary execution id to the pid its process-tree
    /// scan should walk.
    pub fn shell_pid_for_run(&self, run_id: &str) -> Option<i32> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .values()
            .map(|entry| &entry.state)
            .find(|state| !state.activity.is_terminal() && state.run_id == run_id)
            .map(|state| state.shell_pid)
            .filter(|pid| *pid > 0)
    }

    /// Return the most recent hook-activity stamp for `run_id`. Callers use
    /// this as an opaque watermark: equality means no hook arrived since the
    /// snapshot, while a change proves the worker resumed after its Stop.
    ///
    /// Deliberately reads `last_tool_ended_at` alone, never `last_event_at`.
    /// `last_tool_ended_at` is written from exactly one place —
    /// [`Self::apply_event`]'s `PostToolUse` arm — so it can only advance on
    /// a real hook from the worker. `last_event_at` is also stamped by
    /// engine-side inference ([`Self::mark_stalled_spawns`],
    /// [`Self::mark_errored`]) that runs with no worker activity at all;
    /// treating it as proof of resumption would let the engine's own
    /// bookkeeping (e.g. an events-socket decode failure) retire a
    /// suppressed nudge for a worker that never actually resumed — the
    /// exact fail-closed failure mode
    /// [`crate::completion::WorkerCompletionHandler::recheck_background_nudge`]
    /// must avoid. `None` here means "no hook-only evidence available yet",
    /// not "nothing changed" — callers must treat it as inconclusive rather
    /// than as license to retire tracking.
    pub fn activity_watermark_for_run(&self, run_id: &str) -> Option<String> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .values()
            .find(|entry| !entry.state.activity.is_terminal() && entry.state.run_id == run_id)
            .and_then(|entry| entry.state.last_tool_ended_at.clone())
    }

    /// True iff a live state entry exists for `run_id` whose activity
    /// indicates the worker is still attached to the slot. Used by
    /// `RequestExecution` to detect "the latest execution is
    /// non-terminal on paper but the worker is gone" — that's the
    /// stale-`waiting_human` shape that would otherwise make a
    /// kanban-driven re-dispatch a silent no-op.
    ///
    /// `Terminated` and `Errored` count as **not** live: the slot is
    /// no longer holding the run open. Everything else
    /// (`Spawning`/`Working`/`WaitingForInput`/`Idle`) does.
    pub fn is_run_live(&self, run_id: &str) -> bool {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .values()
            .any(|entry| entry.state.run_id == run_id && !entry.state.activity.is_terminal())
    }

    /// Return the current [`WorkerActivity`] for the non-terminal slot
    /// running `run_id`, or `None` if no such slot exists. Used by the
    /// merge-poller staged-URL recheck path to decide whether a live
    /// worker is mid-turn (`Working`) — finalizing while mid-turn reaps
    /// the worker before its remaining prompt steps run. If duplicate live
    /// slots exist for a run, prefers `Working` conservatively.
    pub fn activity_for_run(&self, run_id: &str) -> Option<WorkerActivity> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        let mut first = None;
        for state in guard.values().map(|entry| &entry.state) {
            if state.activity.is_terminal() || state.run_id != run_id {
                continue;
            }
            if state.activity == WorkerActivity::Working {
                return Some(WorkerActivity::Working);
            }
            first.get_or_insert(state.activity);
        }
        first
    }

    /// Return `last_event_at` for the non-terminal slot running `run_id`.
    /// Prefer a `Working` slot when duplicates exist so the mid-turn PR
    /// completion horizon is measured against the activity that is actually
    /// blocking terminalization.
    pub fn last_event_at_for_run(&self, run_id: &str) -> Option<String> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        let mut first = None;
        for state in guard.values().map(|entry| &entry.state) {
            if state.activity.is_terminal() || state.run_id != run_id {
                continue;
            }
            if state.activity == WorkerActivity::Working {
                return state.last_event_at.clone();
            }
            if first.is_none() {
                first = state.last_event_at.clone();
            }
        }
        first
    }

    /// Return `current_tool` (a tool in flight — an unbalanced `PreToolUse`)
    /// for the non-terminal slot running `run_id`. Mirrors
    /// [`Self::last_event_at_for_run`]'s duplicate-slot preference so the two
    /// stay consistent when read together for liveness corroboration — see
    /// [`crate::durable_liveness::corroborating_liveness`].
    pub fn current_tool_for_run(&self, run_id: &str) -> Option<String> {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        let mut first = None;
        for state in guard.values().map(|entry| &entry.state) {
            if state.activity.is_terminal() || state.run_id != run_id {
                continue;
            }
            if state.activity == WorkerActivity::Working {
                return state.current_tool.clone();
            }
            if first.is_none() {
                first = state.current_tool.clone();
            }
        }
        first
    }

    /// Install the source parked workers' declared waits are read from.
    /// Called once, when the engine wires its wait registry.
    pub fn set_wait_source(&self, source: std::sync::Arc<dyn DeclaredWaitSource>) {
        *self
            .collaborators
            .wait_source
            .lock()
            .expect("wait source mutex poisoned") = Some(source);
    }

    fn wait_source(&self) -> Option<SharedWaitSource> {
        self.collaborators
            .wait_source
            .lock()
            .expect("wait source mutex poisoned")
            .clone()
    }

    /// Re-read every parked slot's declared wait and native background-task
    /// evidence and move it accordingly: a live wait or running native
    /// background command makes it `WaitingOnWork`; a wait that expired without
    /// a re-wake makes it `WaitOverdue`; no remaining work with native evidence
    /// returns it to `Idle`. Hook events only fire while the worker is active,
    /// so this periodic pass is what notices a deadline passing or a background
    /// task finishing on a silent worker.
    ///
    /// Returns `(slot, prior, new)` for every slot that changed, so callers
    /// can broadcast and mirror `WaitingForInput` transitions onto the durable
    /// row (this pass is off the hook-dispatch path).
    pub fn reconcile_declared_waits(&self, now_epoch_secs: i64) -> Vec<(u8, WorkerActivity, WorkerActivity)> {
        let Some(source) = self.wait_source() else {
            return Vec::new();
        };
        let evidence = self.parked_evidence(now_epoch_secs);
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let mut changed = Vec::new();
        for (slot_id, entry) in guard.iter_mut() {
            entry.meta.parked_activity = evidence.get(&entry.state.run_id).copied().flatten();
            let snapshot = WaitSnapshot {
                wait: source.declared_wait(&entry.state.run_id, now_epoch_secs),
                identity: source.wait_identity(&entry.state.run_id),
            };
            observe_wait_declaration(&mut entry.meta, snapshot);
            let wait = effective_wait(
                snapshot.wait,
                lapsed_wait_consumed(&entry.meta, snapshot.identity.as_ref()),
            );
            let parked = matches!(
                entry.state.activity,
                WorkerActivity::Idle
                    | WorkerActivity::WaitingForInput
                    | WorkerActivity::WaitingOnWork
                    | WorkerActivity::WaitOverdue
            );
            let next = if parked {
                parked_activity::classify(&entry.meta, wait)
            } else {
                None
            }
            .or_else(|| reconcile_parked(entry.state.activity, entry.meta.blocking_prompt_pending, wait));
            if let Some(next) = next.filter(|next| *next != entry.state.activity) {
                changed.push((*slot_id, entry.state.activity, next));
                entry.state.activity = next;
                note_wait_park(&mut entry.meta, wait, snapshot.identity);
            }
        }
        changed
    }

    /// Record confirmed death without inventing a driver event or refreshing its summary.
    ///
    /// Sets the `observed_dead` fence so buffered hooks cannot restore the
    /// slot; only [`Self::register_readoption`] (same-run) or
    /// [`Self::revive_from_liveness_inference`] clears it.
    pub fn mark_terminated(&self, run_id: &str) -> bool {
        self.terminate_run(run_id, true)
    }

    /// Show the slot as exited without fencing hooks or stopping later revival.
    ///
    /// Used for inferred tmux death that still has a live PID: the pane must
    /// not display as working, but a subsequent `Alive` inspection or a
    /// driver hook must still be able to recover the slot.
    pub fn mark_terminated_display(&self, run_id: &str) -> bool {
        self.terminate_run(run_id, false)
    }

    fn terminate_run(&self, run_id: &str, fence: bool) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(entry) = guard.values_mut().find(|entry| entry.state.run_id == run_id) else {
            return false;
        };
        let fenced = fence && !entry.meta.observed_dead;
        if fence {
            entry.meta.observed_dead = true;
        }
        if entry.state.activity != WorkerActivity::Terminated {
            entry.meta.inferred_terminated = true;
            entry.meta.activity_before_termination = Some(entry.state.activity);
        }
        let state = &mut entry.state;
        let changed = state.activity != WorkerActivity::Terminated;
        state.activity = WorkerActivity::Terminated;
        state.current_tool = None;
        state.recovery_status = None;
        state.recovery_resume_at = None;
        fenced || changed
    }

    /// Whether confirmed death has fenced this run's hook stream.
    pub fn is_observed_dead(&self, run_id: &str) -> bool {
        let guard = self.inner.lock().expect("registry mutex poisoned");
        guard
            .values()
            .any(|entry| entry.state.run_id == run_id && entry.meta.observed_dead)
    }

    /// Clear the death fence and restore activity from driver/checkpoint
    /// evidence. Ordinary buffered hooks cannot do this.
    ///
    /// Returns `true` when the slot changed (fence cleared and/or activity
    /// restored), so callers can broadcast.
    pub fn revive_from_liveness_inference(&self, run_id: &str) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(entry) = guard.values_mut().find(|entry| entry.state.run_id == run_id) else {
            return false;
        };
        if !entry.meta.observed_dead && !entry.meta.inferred_terminated {
            return false;
        }
        revive_slot_entry(entry)
    }

    /// Replace the live-status string for `slot_id` and stamp
    /// `live_status_at` with the current ISO-8601 timestamp. Returns
    /// `true` iff the entry actually changed — callers gate the
    /// `broadcast_live_worker_states` push on this exactly like
    /// [`Self::apply_event`] does.
    ///
    /// Pass `Some(text)` to set the field and `None` to clear it
    /// (used when a worker has been idle long enough that the prior
    /// summary would be misleading). Clearing also wipes
    /// `live_status_at` so the staleness UI never has a dangling
    /// timestamp.
    ///
    /// Returns `false` if no entry exists for the slot (event
    /// arrived before spawn registered, or after release) — the
    /// caller treats that as a benign drop, mirroring `apply_event`.
    ///
    /// Reject writes after termination, including an in-flight model response.
    /// The trigger fan-in owns the remaining cadence policy.
    pub fn set_live_status(&self, slot_id: u8, status: Option<String>) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(state) = guard.get_mut(&slot_id).map(|entry| &mut entry.state) else {
            return false;
        };
        if state.activity == WorkerActivity::Terminated {
            return false;
        }
        match (&status, &state.live_status) {
            (None, None) => {
                // Already cleared; nothing to broadcast.
                false
            }
            (None, Some(_)) => {
                // Clearing wipes both halves of the pair so the
                // staleness UI never has a dangling timestamp.
                state.live_status = None;
                state.live_status_at = None;
                true
            }
            (Some(_), _) => {
                // Always advance the timestamp on a successful set —
                // the staleness UI keys off it and the broadcast cost
                // (8 slots × < 1 KiB at < 1 Hz aggregate) is the
                // budget the design's Q6 already accepted. The
                // text-equality short-circuit was tempting but would
                // freeze `last_status_at` until the model picked a
                // different phrasing, which is exactly the
                // "no summarizer activity for >5min" stale signal
                // we'd then misfire on.
                state.live_status = status;
                state.live_status_at = Some(current_iso8601());
                true
            }
        }
    }

    /// Replace the `recovery_status` banner for `slot_id` — set by
    /// [`crate::transient_recovery`] while a slot is being auto-recovered
    /// from a transient Claude API error. Returns `true` iff the entry
    /// actually changed.
    ///
    /// Deliberately independent of [`Self::set_live_status`]: that
    /// field's owner (the live-status summarizer loop) clears it after
    /// ~30s of continuous `Idle`, which is shorter than the
    /// transient-recovery grace period — coupling the two would have
    /// the recovery banner wiped before a human ever saw it. This field
    /// is instead cleared by [`Self::apply_event`] the moment any hook
    /// event arrives (proof the worker resumed) or by [`Self::release_slot`]
    /// when the slot is torn down.
    pub fn set_recovery_status(&self, slot_id: u8, status: Option<String>) -> bool {
        self.set_recovery_wait(slot_id, status, None)
    }

    /// Atomically replace recovery text and its optional automatic-resume deadline.
    pub fn set_recovery_wait(&self, slot_id: u8, status: Option<String>, resume_at: Option<i64>) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(state) = guard.get_mut(&slot_id).map(|entry| &mut entry.state) else {
            return false;
        };
        let resume_at = status.as_ref().and(resume_at);
        if state.recovery_status == status && state.recovery_resume_at == resume_at {
            return false;
        }
        state.recovery_status = status;
        state.recovery_resume_at = resume_at;
        true
    }

    /// Show (or clear) an in-flight Bedrock HTTP `429` retry on the slot that
    /// owns `run_id`, e.g. `"Retrying Bedrock 429 (attempt 3, backoff 8.4s)"`.
    ///
    /// Shares the `recovery_status` banner but never disturbs text owned by
    /// another writer: a status is written only when the banner is empty or
    /// already a Bedrock retry, and cleared only when it is one. A new retry
    /// text also stamps `last_event_at`, because a worker waiting out a
    /// transport backoff is alive and must not read as silent. Returns `true`
    /// iff the entry changed (callers gate the live-state broadcast on it).
    pub fn set_bedrock_retry_status_for_run(&self, run_id: &str, status: Option<String>) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(state) = guard
            .values_mut()
            .map(|entry| &mut entry.state)
            .find(|state| state.run_id == run_id)
        else {
            return false;
        };
        if state.activity == WorkerActivity::Terminated {
            return false;
        }
        let owns_banner = state
            .recovery_status
            .as_deref()
            .is_none_or(|current| current.starts_with(BEDROCK_RETRY_STATUS_PREFIX));
        if !owns_banner || state.recovery_status == status {
            return false;
        }
        if status.is_some() {
            state.last_event_at = Some(current_iso8601());
        }
        state.recovery_status = status;
        state.recovery_resume_at = None;
        true
    }

    /// Mark a slot as errored. Used when the events socket fails to
    /// decode a payload or repeatedly drops connections. Returns
    /// `true` if the entry actually changed.
    pub fn mark_errored(&self, slot_id: u8) -> bool {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let Some(state) = guard.get_mut(&slot_id).map(|entry| &mut entry.state) else {
            return false;
        };
        if state.activity == WorkerActivity::Errored {
            return false;
        }
        state.activity = WorkerActivity::Errored;
        state.current_tool = None;
        state.last_event_at = Some(current_iso8601());
        true
    }

    /// Detect worker slots stuck in `Spawning` with no hook events for
    /// longer than `threshold_secs` seconds and transition them off
    /// `Spawning`, onto whichever activity the driver's own liveness
    /// evidence actually supports.
    ///
    /// The initial directory-trust prompt that Claude Code shows at
    /// session startup (for models that use `--permission-mode auto`)
    /// fires *before* `SessionStart`, so no hook event ever arrives and
    /// the normal `Notification`→`WaitingForInput` path is never
    /// triggered. An unattended headless worker can never answer the
    /// prompt, so the run stalls indefinitely with no UI signal. This
    /// method is the detection path: if `last_event_at` is `None` (no
    /// hook at all) and the slot has been in `Spawning` for more than
    /// `threshold_secs` seconds, the activity is promoted so the existing
    /// kanban dot fires instead of sitting on the `Spawning`/unknown icon.
    ///
    /// **Requires `shell_pid > 0`.** A slot that never reported a shell
    /// pid at all has produced no evidence that any process — let alone
    /// one blocked on an interactive prompt — ever started. Promoting
    /// such a slot to `WaitingForInput` is exactly the 2026-07-03/04
    /// false-live incident: the slot sat at `activity=waiting_for_input,
    /// shell_pid=0` forever, presenting as "the worker needs a human"
    /// when there was nothing an operator could attach to and answer.
    /// A pid-less spawn stall is a different failure class, left in
    /// `Spawning` here and handled instead by
    /// `crate::spawn_ack_sweep::run_one_pass`, which terminal-fails and
    /// redispatches it after a longer grace window.
    ///
    /// **Two liveness bases, branched on `awaiting_input_capable`.** A
    /// driver's capability declaration decides which claim Boss is allowed
    /// to make, not whether it may claim anything at all:
    ///
    /// - A driver that declares `Capability::AwaitingInputSignal` (Claude)
    ///   gets the directory-trust-prompt promotion above when native
    ///   background-activity evidence is disabled (legacy mode): silence alone
    ///   (`last_event_at == None`) is read as "blocked on the initial prompt"
    ///   and promoted to `WaitingForInput`. With native evidence enabled, a
    ///   silent start without a driver signal stays `Spawning` until a real
    ///   signal arrives.
    /// - A driver that omits it (Codex, Grok) never gets that promotion —
    ///   guessing "awaits a human" from silence is exactly the kind of
    ///   "no events for N seconds ⇒ assume blocked" leap `apply_event`
    ///   refuses to make for an untrusted `Notification` from the same
    ///   driver class. But the omission is a claim about the *stream*, not
    ///   about whether Boss has any evidence at all — `meta.driver_signal_at`
    ///   is a *different*, capability-independent fact: a driver-originated
    ///   signal (a hook event, or a resolved `transcript_path`) has been
    ///   observed for this run. For a file-ingress driver like Codex that
    ///   fires as soon as discovery sees the rollout grow — even while the
    ///   first `session_meta` line is still incomplete — and again when
    ///   `AgentJsonlProgressManager` attaches. Proof the process is alive
    ///   and has begun writing its transcript, well before the reader has
    ///   parsed (let alone dispatched) a single complete record. Wait a
    ///   full turn's `thinking` before the first parseable line and this
    ///   sweep is the only thing that would otherwise notice the worker is
    ///   stuck showing `Spawning`/unknown. When that proof exists, the
    ///   honest claim is
    ///   `Idle` — alive, no specific claim about what it is doing — never
    ///   `WaitingForInput`, which this driver class gave no basis for. When
    ///   even that proof is absent, this sweep still leaves the slot in
    ///   `Spawning` rather than guess; `dead_pid_sweep`'s process-liveness
    ///   backstop and driver-start verification (below) are the honest
    ///   fallback for that case.
    ///
    /// ## Reconciliation with driver-start verification
    ///
    /// Both promotion decisions above are *presentation* decisions — "what
    /// may Boss claim this worker is doing?" — and neither decides whether
    /// the slot keeps its resources. Before driver-start verification
    /// existed, the capability skip did exactly that by omission: it left
    /// grok's never-started spawn parked at `Spawning` forever, and the
    /// promotion in the capability-declaring case moved the slot out of
    /// `Spawning` where `spawn_ack_sweep`'s activity filter could no longer
    /// see it. Neither escape survives now:
    ///
    /// - [`Self::unverified_driver_starts`] reads only `driver_signal_at`
    ///   and `spawned_at`, so it is blind to activity, capability and pid
    ///   and covers every branch above identically.
    /// - The `last_event_at` this method synthesizes below is explicitly
    ///   NOT a driver signal. It moves the display timestamp only;
    ///   `driver_signal_at` is untouched (and, in the `Idle` branch, was
    ///   already set by the real driver-originated signal that justified
    ///   the promotion — this method never writes it), so a promotion here
    ///   can never vouch for a driver that never ran.
    ///
    /// Returns the slot IDs that were changed so callers can broadcast
    /// the updated snapshot. Normal-running workers (whose `SessionStart`
    /// hook fires within seconds of spawn) always have `last_event_at`
    /// set before the threshold elapses; this method ignores them.
    pub fn mark_stalled_spawns(&self, now_epoch_secs: i64, threshold_secs: i64) -> Vec<u8> {
        let evidence = self.parked_evidence(now_epoch_secs);
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let cutoff = now_epoch_secs.saturating_sub(threshold_secs);
        let mut changed = Vec::new();
        for (slot_id, SlotEntry { state, meta }) in guard.iter_mut() {
            if state.activity != WorkerActivity::Spawning {
                continue;
            }
            if state.shell_pid <= 0 {
                // No process has reported in at all — `spawn_ack_sweep`
                // owns this slot, not the directory-trust-prompt path.
                continue;
            }
            if state.last_event_at.is_some() {
                // SessionStart (or any other hook) already fired — the
                // worker is past the startup phase; not our concern.
                continue;
            }
            if meta.spawned_at > cutoff {
                // Spawned too recently; give the worker more time.
                continue;
            }
            if meta.semantic_progress_at.is_some() {
                // A checkpoint-seeded driver is past startup; an unknown
                // restored turn is not a directory-trust prompt.
                continue;
            }
            let native = evidence.get(&state.run_id).is_some_and(Option::is_some);
            let promoted = if meta.awaiting_input_capable && !native {
                WorkerActivity::WaitingForInput
            } else if meta.driver_signal_at.is_some() {
                // No capability-backed basis to claim "awaits a human", but
                // real driver-originated evidence (a hook, or — for Codex —
                // rollout file growth during discovery, or attach) says the
                // process is alive. See the branch above for why `Idle`,
                // not `WaitingForInput`, is the only honest claim here.
                WorkerActivity::Idle
            } else {
                // Neither a capability-backed guess nor driver-originated
                // evidence exists yet. Leave it in `Spawning` rather than
                // guess, mirroring the zero-pid case above; `dead_pid_sweep`'s
                // backstop and driver-start verification's reap are the
                // honest fallback for this case (see the design doc's
                // "ProgressObservation minimum-fidelity tier" decision).
                continue;
            };
            state.activity = promoted;
            // Display timestamp only — this is the engine narrating its
            // own inference, not the driver reporting in. `driver_signal_at`
            // is deliberately NOT written here: if it were, this promotion
            // would silently satisfy driver-start verification and re-open
            // the hole. See `unverified_driver_starts`.
            state.last_event_at = Some(iso8601_utc(now_epoch_secs));
            changed.push(*slot_id);
        }
        changed
    }

    /// Downgrade `Spawning` slots whose `last_event_at` is older than
    /// `threshold_secs` to `Idle`.
    ///
    /// Complements [`Self::mark_stalled_spawns`]: that method only
    /// considers slots that have *never* received a hook
    /// (`last_event_at == None`) and promotes them to
    /// `WaitingForInput` under the directory-trust-prompt hypothesis.
    /// This method owns the complementary lie — a slot that *did*
    /// receive a hook (so `last_event_at` is set) but is still
    /// advertising `Spawning`. That shape arises when:
    ///
    /// - `SessionStart(Resume)` stamps `last_event_at` without leaving
    ///   `Spawning` (deliberate: reattach/spawn-ack need a proof-of-life
    ///   signal that does not claim the worker is past spawn), then
    /// - `events.sock` degrades and no further hooks arrive.
    ///
    /// After the threshold the honest claim is "we saw life, then
    /// silence" — `Idle` — not "still spawning". Leaves
    /// `last_event_at == None` alone (stalled-spawn / spawn-ack own
    /// that), and never touches non-`Spawning` activities
    /// (`Working` with a long think, `WaitingForInput` while a human
    /// decides, …).
    ///
    /// Returns the slot IDs that changed so callers can broadcast.
    pub fn downgrade_stale_activity(&self, now_epoch_secs: i64, threshold_secs: i64) -> Vec<u8> {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        let cutoff = iso8601_utc(now_epoch_secs.saturating_sub(threshold_secs));
        let mut changed = Vec::new();
        for (slot_id, entry) in guard.iter_mut() {
            let state = &mut entry.state;
            if state.activity != WorkerActivity::Spawning {
                continue;
            }
            let Some(last) = state.last_event_at.as_deref() else {
                // No event yet — mark_stalled_spawns / spawn_ack_sweep.
                continue;
            };
            // Fixed-width ISO-8601: lexicographic order == chronological.
            if last >= cutoff.as_str() {
                continue;
            }
            state.activity = WorkerActivity::Idle;
            state.current_tool = None;
            changed.push(*slot_id);
        }
        changed
    }

    /// Override the recorded spawn timestamp for `slot_id`. Only
    /// available in tests — production code always uses the wall-clock
    /// time stamped by `register_spawn`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_spawn_time_for_test(&self, slot_id: u8, epoch_secs: i64) {
        self.__fixture_control().set_spawn_time(slot_id, epoch_secs);
    }

    /// Override `last_event_at` for `slot_id` to an arbitrary ISO-8601
    /// string. Test seam for reproducing a *recycled-slot* live state —
    /// a slot whose `run_id` was replaced for the current execution but
    /// whose `last_event_at` still carries a prior run's timestamp. Only
    /// available in tests; production stamps this wall-clock in
    /// `apply_event`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_last_event_at_for_test(&self, slot_id: u8, last_event_at: impl Into<String>) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.state.last_event_at = Some(last_event_at.into());
        }
    }

    /// Override `last_tool_ended_at` for `slot_id`. Test seam for a
    /// duplicate `PostToolUse` whose ingress timestamp must advance even
    /// though no tool is active.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_last_tool_ended_at_for_test(&self, slot_id: u8, last_tool_ended_at: impl Into<String>) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.state.last_tool_ended_at = Some(last_tool_ended_at.into());
        }
    }

    /// Override `activity` for `slot_id`. Test seam for a `Working` slot
    /// whose tool condition is still [`SemanticToolCondition::Unknown`]
    /// (no Pre/PostToolUse has ever established idle/in-flight).
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_activity_for_test(&self, slot_id: u8, activity: WorkerActivity) {
        self.__fixture_control().set_activity(slot_id, activity);
    }

    /// Override the checkpoint's `tool_condition` for `slot_id` directly,
    /// bypassing [`Self::seed_semantic_progress`]'s no-op guard (which
    /// refuses once `last_event_at` is set). Test seam for reproducing a
    /// driver state reset — the tool condition reverting to
    /// [`SemanticToolCondition::Unknown`] — landing between two
    /// classifications of the same live slot within one sweep pass.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_semantic_tool_condition_for_test(&self, slot_id: u8, tool_condition: SemanticToolCondition) {
        let mut guard = self.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.meta.semantic_tool_condition = tool_condition;
        }
    }

    /// Narrow, test-only control handle over this registry.
    ///
    /// Production callers must never call this; repository boundary checks
    /// restrict access to `testonly` fixture adapters.
    #[doc(hidden)]
    pub fn __fixture_control(&self) -> LiveWorkerFixtureControl<'_> {
        LiveWorkerFixtureControl { registry: self }
    }
}

/// Narrow, test-only control handle over a [`LiveWorkerStateRegistry`].
///
/// Production callers must never construct or use this handle; repository
/// boundary checks restrict access to `testonly` fixture adapters.
#[doc(hidden)]
pub struct LiveWorkerFixtureControl<'a> {
    registry: &'a LiveWorkerStateRegistry,
}

impl LiveWorkerFixtureControl<'_> {
    /// Override `activity` for `slot_id`.
    pub fn set_activity(&self, slot_id: u8, activity: WorkerActivity) {
        let mut guard = self.registry.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.state.activity = activity;
        }
    }

    /// Override the recorded spawn timestamp for `slot_id`.
    pub fn set_spawn_time(&self, slot_id: u8, epoch_secs: i64) {
        let mut guard = self.registry.inner.lock().expect("registry mutex poisoned");
        if let Some(entry) = guard.get_mut(&slot_id) {
            entry.meta.spawned_at = epoch_secs;
        }
    }
}

impl boss_execution_contracts::LiveWorkerLiveness for LiveWorkerStateRegistry {
    fn is_run_live(&self, run_id: &str) -> bool {
        LiveWorkerStateRegistry::is_run_live(self, run_id)
    }

    fn snapshot(&self) -> Vec<LiveWorkerState> {
        LiveWorkerStateRegistry::snapshot(self)
    }

    fn release_slot_for_run(&self, run_id: &str) -> Option<u8> {
        LiveWorkerStateRegistry::release_slot_for_run(self, run_id)
    }

    fn release_persona_for_run(&self, run_id: &str) {
        LiveWorkerStateRegistry::release_persona_for_run(self, run_id)
    }

    fn last_event_at_for_run(&self, run_id: &str) -> Option<String> {
        LiveWorkerStateRegistry::last_event_at_for_run(self, run_id)
    }

    fn current_tool_for_run(&self, run_id: &str) -> Option<String> {
        LiveWorkerStateRegistry::current_tool_for_run(self, run_id)
    }
}

impl boss_execution_contracts::DriverSignals for LiveWorkerStateRegistry {
    fn has_driver_signal_for_run(&self, run_id: &str) -> bool {
        LiveWorkerStateRegistry::has_driver_signal_for_run(self, run_id)
    }

    fn first_hook_event_for_run(&self, run_id: &str) -> Option<String> {
        LiveWorkerStateRegistry::first_hook_event_for_run(self, run_id)
    }

    fn commit_never_started_reap(&self, slot_id: u8, run_id: &str) -> boss_execution_contracts::NeverStartedReap {
        use boss_execution_contracts::NeverStartedReap;
        match self.confirm_never_started_reap(slot_id, run_id) {
            NeverStartedReapCommit::Committed { .. } => NeverStartedReap::Committed,
            NeverStartedReapCommit::DriverSignalled => NeverStartedReap::DriverSignalled,
            NeverStartedReapCommit::SlotGone => NeverStartedReap::SlotGone,
            NeverStartedReapCommit::AlreadyCommitted => NeverStartedReap::AlreadyCommitted,
        }
    }

    fn has_prompt_accepted_for_run(&self, run_id: &str) -> bool {
        LiveWorkerStateRegistry::has_prompt_accepted_for_run(self, run_id)
    }

    fn commit_unsubmitted_reap(&self, slot_id: u8, run_id: &str) -> boss_execution_contracts::UnsubmittedReap {
        self.confirm_unsubmitted_reap(slot_id, run_id)
    }
}
fn current_iso8601() -> String {
    let secs = boss_engine_utils::epoch_time::now_epoch_secs();
    boss_engine_utils::iso8601::format_epoch_iso8601(secs)
}

/// Format `epoch_secs` as the same fixed-width ISO-8601 UTC string
/// (`YYYY-MM-DDTHH:MM:SSZ`) the registry stamps into `last_event_at`.
/// Because the format is fixed-width, lexicographic string ordering
/// matches chronological ordering — the stale-worker sweep builds a
/// cutoff timestamp with this and compares `last_event_at < cutoff`
/// directly, with no date parsing.
pub fn iso8601_utc(epoch_secs: i64) -> String {
    boss_engine_utils::iso8601::format_epoch_iso8601(epoch_secs)
}

/// Map a durable semantic checkpoint onto display activity.
///
/// `None` means there is no turn evidence: callers must preserve known
/// activity rather than infer an idle or working turn.
fn activity_from_semantic(turn: SemanticTurnCondition, tool: SemanticToolCondition) -> Option<WorkerActivity> {
    match (turn, tool) {
        (SemanticTurnCondition::InTurn, _) | (SemanticTurnCondition::Unknown, SemanticToolCondition::InFlight) => {
            Some(WorkerActivity::Working)
        }
        (SemanticTurnCondition::Ended, _) => Some(WorkerActivity::Idle),
        (SemanticTurnCondition::Unknown, _) => None,
    }
}

/// Clear the death fence and restore the activity recorded before termination.
/// Without a saved activity, use semantic evidence; absent either, retain the
/// displayed activity rather than inventing a working turn.
fn revive_slot_entry(entry: &mut SlotEntry) -> bool {
    let was_fenced = entry.meta.observed_dead;
    entry.meta.observed_dead = false;
    entry.meta.inferred_terminated = false;
    let previous = entry.state.activity;
    entry.state.activity = entry
        .meta
        .activity_before_termination
        .take()
        .or_else(|| activity_from_semantic(entry.meta.semantic_turn_condition, entry.meta.semantic_tool_condition))
        .unwrap_or(previous);
    was_fenced || previous != entry.state.activity
}

#[cfg(test)]
mod tests;
