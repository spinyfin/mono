//! Worker pane, viewer, pane-delivery, and probe state.
//!
//! Held as one field on [`super::ServerState`] so pane and probe features edit
//! this file instead of growing the shared server-state struct.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};

use tokio::sync::{Mutex, oneshot};

use super::pane_viewers::PaneViewers;
use super::probes::{InFlightProbe, PendingProbe, ProbeRecord};

/// One outstanding waiter for a `UserPromptSubmit` hook that would
/// confirm a specific pane-injection attempt. See the
/// [`PaneState::delivery_waiters`] field docs for why these are kept
/// in a per-run `Vec` rather than a single slot.
pub(super) struct DeliveryWaiter {
    pub(super) token: u64,
    /// The (normalized) text this waiter is trying to match against
    /// an arriving `UserPromptSubmit` prompt.
    pub(super) match_text: String,
    pub(super) tx: oneshot::Sender<String>,
}

/// Pane, viewer, pane-delivery, and probe state previously inlined on
/// [`super::ServerState`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct PaneState {
    /// Read-only remote pane viewers: one capture task per run being watched.
    #[builder(default)]
    pub(super) viewers: PaneViewers,
    /// Optional tmux controller override for pane delivery. Production uses
    /// the preflighted executable; tests inject a command runner.
    #[builder(default = Arc::new(std::sync::RwLock::new(None)))]
    pub(super) delivery_tmux_override: Arc<std::sync::RwLock<Option<boss_tmux::Tmux>>>,
    /// Executions whose startup pane reconcile could not ask the app about
    /// pane presence. App registration consumes this one-shot restart cohort;
    /// ordinary in-flight executions must never be retried here because a
    /// dispatch may still be completing its initial pane-spawn round-trip.
    #[builder(default)]
    pub(super) startup_retry_ids: Arc<StdMutex<HashSet<String>>>,
    /// Serialize app viewer allocation independently of tmux worker creation.
    #[builder(default = Arc::new(Mutex::new(())))]
    pub(super) attach_lock: Arc<Mutex<()>>,
    /// Pending probes per run, FIFO. Each entry is the engine-minted
    /// `probe_id` paired with the verbatim text the caller queued.
    /// The events-socket consumer pops one entry per `Stop` hook event
    /// for the matching run and types it into the worker pane via tmux
    /// `send-keys`.
    #[builder(default)]
    pub(super) pending_probes: StdMutex<HashMap<String, VecDeque<PendingProbe>>>,
    /// Probes that have been dispatched into a worker pane and are
    /// awaiting the *next* `Stop` boundary so the engine can extract
    /// the worker's reply from its transcript and emit
    /// `FrontendEvent::ProbeReplied`. One entry per run at most — the
    /// next Stop after dispatch consumes it. The transcript byte
    /// offset captured at dispatch time bounds the read, so we don't
    /// re-emit text that pre-dated the probe.
    #[builder(default)]
    pub(super) in_flight_probes: StdMutex<HashMap<String, InFlightProbe>>,
    /// Per-`probe_id` delivery record: the run it targets, whether it was
    /// urgent, its current [`super::ProbeDeliveryState`] and an optional
    /// operator-facing note. Written at each transition (queued / injected /
    /// consumed / buffered / unconfirmed / replied) and read by
    /// `dispatch_probe_reply_on_stop`, by the `ProbeStatus` RPC that
    /// `bossctl probe-status` calls, and by tests asserting the corrected
    /// no-auto-redelivery behavior. See [`ProbeRecord`].
    #[builder(default)]
    pub(super) probe_lifecycle: StdMutex<HashMap<String, ProbeRecord>>,
    /// `probe_id` → `run_id` for a probe queued through the human/coordinator
    /// `ProbeRun` RPC, whose acceptance is the documented ack gesture for a
    /// worker-declared effort-escalation/blocker signal. Resolving the
    /// run's open `worker_signal` attention items at *accept* time — rather
    /// than at actual delivery — created an asymmetry worse than either half
    /// alone: the auto-nudge suppression lifted because the attention read
    /// resolved, while the acknowledgement text itself could still be
    /// abandoned/orphaned and never reach the worker. An entry here is
    /// resolved (and removed) the moment that probe's lifecycle first
    /// reaches [`super::ProbeDeliveryState::is_delivered`] in
    /// [`super::ServerState::set_probe_lifecycle_detail`] — the single choke point
    /// every settlement path already writes through — so a probe that never
    /// gets delivered leaves the attention exactly as open as the signal it
    /// answers.
    #[builder(default)]
    pub(super) probe_worker_signal_resolution: StdMutex<HashMap<String, String>>,
    /// One-shot waiters for the next `UserPromptSubmit` hook on a
    /// run, keyed by `run_id`. Each run can have *multiple* waiters
    /// registered concurrently (an urgent probe and a chore-update
    /// notice can both be mid-flight within the same verification
    /// window — they run from unrelated call sites with no shared
    /// serialization), so entries are stored in a `Vec` alongside the
    /// text each waiter is trying to confirm. `resolve_delivery_waiter`
    /// resolves only the entry whose `match_text` is contained in the
    /// arrived prompt (normalized for whitespace/reflow), so an
    /// unrelated prompt from the worker can't steal a waiter that was
    /// registered for different injected text, and a second concurrent
    /// registration for the same run no longer drops the first.
    #[builder(default)]
    pub(super) delivery_waiters: StdMutex<HashMap<String, Vec<DeliveryWaiter>>>,
    /// Mint tokens for [`Self::delivery_waiters`] entries so
    /// `take_delivery_waiter` can remove exactly the waiter a given
    /// `inject_pane_text_verified` call registered, even when other
    /// waiters for the same run are concurrently outstanding.
    #[builder(default)]
    pub(super) next_delivery_token: AtomicU64,
    /// Monotonic counter used to mint probe ids (`probe-{n}`). Probe
    /// ids only need to be unique for the lifetime of one engine
    /// process — they correlate a `ProbeRun` request with its
    /// follow-up `ProbeReplied` push, and clients don't persist them.
    #[builder(default = AtomicU64::new(1))]
    pub(super) next_probe_id: AtomicU64,
    /// Bumped when the registered app session is replaced so an in-flight
    /// viewer-reattach retry aborts instead of talking to a new session.
    #[builder(default)]
    pub(super) viewer_reattach_epoch: AtomicU64,
    /// True while a backed-off viewer reattach retry is sleeping.
    #[builder(default)]
    pub(super) viewer_reattach_retry_scheduled: AtomicBool,
    /// Consecutive failed reconcile passes for the current app session.
    #[builder(default)]
    pub(super) viewer_reattach_retry_attempt: AtomicU32,
}

impl Default for PaneState {
    fn default() -> Self {
        Self::builder().build()
    }
}
