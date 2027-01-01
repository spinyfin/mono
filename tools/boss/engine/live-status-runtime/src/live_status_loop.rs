//! Per-slot trigger fan-in for the live-status summarizer.
//!
//! [`LiveStatusManager`] owns one tokio task per active worker slot.
//! The task wakes up on any of:
//!
//! 1. **Stop hook** — the worker just finished a turn; transcript is
//!    fresh.
//! 2. **Every K-th PostToolUse** (default K = 5) — catches long
//!    working stretches that don't hit a Stop.
//! 3. **Activity transition** — the moment `activity` flips to
//!    `WaitingForInput` or `Errored` we write the literal label
//!    directly so the UI never lies about "what the worker is doing".
//! 4. **Timer floor** — every 60s if the worker is `Working` and none
//!    of (1)–(3) has fired in that window. Catches a slow turn with
//!    no tool activity.
//!
//! And does *not* fire while `activity` is `Spawning` or
//! `Terminated`. `Idle` is special: we summarize once on the
//! transition (so the card shows "what the worker was doing" rather
//! than the stale prior text), then clear the field after a 30s grace
//! period.
//!
//! Rate limit per slot: at most one summary call in flight at a time,
//! and at most one completed summary per 15s of wall clock. If a
//! Stop arrives during the cool-down the trigger is coalesced — we
//! drop the work, the next event will pick up.
//!
//! Failure modes are silent. A summarizer that times out or returns
//! an empty string leaves the prior `live_status` in place and does
//! not advance `last_success_at`, so the staleness UI takes over
//! after 5 min.
//!
//! See `tools/boss/docs/designs/worker-live-status.md` (Q2 cadence,
//! Q3 budget, Q4 quiet states) for the policy that shapes this loop.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_protocol::WorkerActivity;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use boss_engine_driver::{AgentDriver, TranscriptSessionNormalizer};
use boss_engine_live_worker_state::LiveWorkerStateRegistry;
use boss_engine_utility_model::{UtilityAttribution, UtilityModel};
use boss_metrics::Registry;
use boss_transcript_tail::TranscriptTail;

use crate::live_status::{self, SummarizerOutcome};
pub use crate::worker_refresh_liveness::WorkerRefreshPermit;

#[cfg(test)]
#[path = "live_status_refresh_tests.rs"]
mod refresh_tests;

/// Per-slot diagnostic state captured by the trigger fan-in. The
/// `bossctl live-status debug` verb reads this to give a one-shot view
/// of the pipeline without log-diving — see the chore description for
/// the field-by-field contract. Nothing in this struct is wired into
/// the cooldown/retry logic; it's strictly for observability.
#[derive(Debug, Clone, Default)]
pub struct SlotDebugSnapshot {
    /// Last trigger the per-slot loop received (any variant).
    ///
    /// **Ambiguous on its own.** Both real hook fan-outs and the
    /// per-slot loop's synthetic 60-second timer write this field
    /// with the same `post_tool_use` label. To distinguish, read
    /// `last_real_trigger_*` and `last_synthetic_trigger_at` — these
    /// were added by the 2026-05-12 follow-up to PR #366 specifically
    /// because that ambiguity made it look like real hooks were
    /// arriving when only the synthetic timer was firing.
    pub last_trigger_kind: Option<String>,
    pub last_trigger_at_epoch_s: Option<i64>,
    /// Last trigger received from a real hook fan-out (i.e. a
    /// `notify()` call from `dispatch_live_worker_state`). Excludes
    /// the synthetic timer-floor firings, so a `None` here while
    /// `last_trigger_kind` is `Some` is the smoking gun for
    /// "the synthetic timer is firing but no hooks ever reach the
    /// slot loop".
    pub last_real_trigger_kind: Option<String>,
    pub last_real_trigger_at_epoch_s: Option<i64>,
    pub last_synthetic_trigger_at_epoch_s: Option<i64>,
    /// Outcome tag of the most recent summarizer call (the four
    /// distinguishable cases from [`SummarizerOutcome::tag`]).
    pub last_outcome_tag: Option<String>,
    /// Completed attempts skipped because the transcript buffer was empty
    /// (no content after polling).
    pub empty_transcript_polls: u64,
    /// Human-readable detail for the most recent summarizer call.
    pub last_outcome_detail: Option<String>,
    pub last_outcome_at_epoch_s: Option<i64>,
    /// Timestamp of the most recent `Success` outcome.
    pub last_success_at_epoch_s: Option<i64>,
    /// First 80 chars of the most recent successful summary text.
    pub last_success_text: Option<String>,
    /// Resolved transcript path the loop is tailing, or `None` if the
    /// resolver has not returned a path yet.
    pub transcript_path: Option<String>,
    /// Bytes of redacted prompt text fed to the most recent
    /// summarizer call. Helpful for telling "transcript is empty" from
    /// "transcript is huge".
    pub last_redacted_bytes: Option<usize>,
    /// True if the disabled-slot toggle was active at the time of the
    /// last loop iteration that observed it.
    pub disabled: bool,
}

/// Manager-level diagnostic store. Mutated by per-slot tasks; read by
/// the `live-status debug` RPC handler. Lives behind a single mutex
/// shared by reference; per-slot writes are short and not on the hot
/// path of any user-facing latency budget, so the contention cost is
/// negligible.
#[derive(Default)]
pub struct LiveStatusDebugStore {
    inner: StdMutex<HashMap<u8, SlotDebugSnapshot>>,
}

impl LiveStatusDebugStore {
    pub fn snapshot_for(&self, slot_id: u8) -> SlotDebugSnapshot {
        self.inner
            .lock()
            .expect("debug store mutex poisoned")
            .get(&slot_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn snapshot_all(&self) -> HashMap<u8, SlotDebugSnapshot> {
        self.inner.lock().expect("debug store mutex poisoned").clone()
    }

    fn update<F: FnOnce(&mut SlotDebugSnapshot)>(&self, slot_id: u8, f: F) {
        let mut guard = self.inner.lock().expect("debug store mutex poisoned");
        let entry = guard.entry(slot_id).or_default();
        f(entry);
    }

    fn forget(&self, slot_id: u8) {
        self.inner.lock().expect("debug store mutex poisoned").remove(&slot_id);
    }
}

fn epoch_now() -> i64 {
    boss_engine_utils::epoch_time::now_epoch_secs()
}

// Counter handles for DispatcherStats. Registered via
// `register_metrics` which is called from `boss_engine_app::metrics_init::init_all` at
// engine startup.
boss_metrics::register_counter!(
    DISPATCHER_HOOK_EVENTS_TOTAL,
    "dispatcher.hook_events.total",
    "Total hook events received by dispatch_live_worker_state."
);
boss_metrics::register_counter!(
    DISPATCHER_HOOK_EVENTS_DROPPED_MISSING_RUN_ID,
    "dispatcher.hook_events.dropped_missing_run_id",
    "Hook events dropped because no run_id could be resolved."
);
boss_metrics::register_counter!(
    DISPATCHER_HOOK_EVENTS_WITH_TRANSCRIPT_PATH,
    "dispatcher.hook_events.with_transcript_path",
    "Hook events whose payload carried a non-empty transcript_path."
);
boss_metrics::register_counter!(
    DISPATCHER_HOOK_EVENTS_WITHOUT_TRANSCRIPT_PATH,
    "dispatcher.hook_events.without_transcript_path",
    "Hook events whose payload lacked transcript_path (cache may cover)."
);
boss_metrics::register_counter!(
    DISPATCHER_TRANSCRIPT_PATH_PERSIST_UPDATED,
    "dispatcher.transcript_path_persist.updated",
    "set_run_transcript_path_if_unset calls that updated a work_runs row."
);
boss_metrics::register_counter!(
    DISPATCHER_TRANSCRIPT_PATH_PERSIST_NOOP,
    "dispatcher.transcript_path_persist.noop",
    "Persist calls where the row already had transcript_path set."
);
boss_metrics::register_counter!(
    DISPATCHER_TRANSCRIPT_PATH_PERSIST_ROW_MISSING,
    "dispatcher.transcript_path_persist.row_missing",
    "Persist calls where no matching work_runs row exists yet."
);
boss_metrics::register_counter!(
    DISPATCHER_TRANSCRIPT_PATH_PERSIST_ERR,
    "dispatcher.transcript_path_persist.err",
    "Persist calls that returned Err (DB write failed)."
);
boss_metrics::register_counter!(
    DISPATCHER_TRANSCRIPT_PATH_PERSIST_FROM_CACHE,
    "dispatcher.transcript_path_persist.from_cache",
    "Persist calls that resolved transcript_path from the in-memory cache."
);
boss_metrics::register_counter!(
    DISPATCHER_HOOK_EVENTS_FOR_TERMINAL_EXECUTION,
    "dispatcher.hook_events.for_terminal_execution",
    "Hook events that arrived for an execution the engine already considers terminal \
     (a run believed dead is demonstrably alive) — each triggers a loud reconcile log."
);

/// Register every DispatcherStats counter handle with `registry`.
/// Called once from `boss_engine_app::metrics_init::init_all` at engine startup so duplicate-name
/// panics surface at boot rather than on the first increment.
pub fn register_metrics(registry: &Registry) {
    registry.register_counter(&DISPATCHER_HOOK_EVENTS_TOTAL);
    registry.register_counter(&DISPATCHER_HOOK_EVENTS_DROPPED_MISSING_RUN_ID);
    registry.register_counter(&DISPATCHER_HOOK_EVENTS_WITH_TRANSCRIPT_PATH);
    registry.register_counter(&DISPATCHER_HOOK_EVENTS_WITHOUT_TRANSCRIPT_PATH);
    registry.register_counter(&DISPATCHER_TRANSCRIPT_PATH_PERSIST_UPDATED);
    registry.register_counter(&DISPATCHER_TRANSCRIPT_PATH_PERSIST_NOOP);
    registry.register_counter(&DISPATCHER_TRANSCRIPT_PATH_PERSIST_ROW_MISSING);
    registry.register_counter(&DISPATCHER_TRANSCRIPT_PATH_PERSIST_ERR);
    registry.register_counter(&DISPATCHER_TRANSCRIPT_PATH_PERSIST_FROM_CACHE);
    registry.register_counter(&DISPATCHER_HOOK_EVENTS_FOR_TERMINAL_EXECUTION);
}

/// Engine-wide counters for the hook-event dispatcher. One instance
/// is shared by `Arc` from `ServerState` so every call into
/// `dispatch_live_worker_state` can bump the appropriate counters.
///
/// After phase-4 migration the per-counter state lives in the framework
/// registry (`self.metrics`). The `inc_*` methods are kept as one-release
/// compat shims so call sites compile without change; a follow-up chore
/// will delete them once call sites move to the handles directly.
pub struct DispatcherStats {
    metrics: Arc<Registry>,
    /// Last hook event the dispatcher processed. Held behind a mutex
    /// rather than atomics because the run id is a String.
    last_hook: StdMutex<Option<LastHookSnapshot>>,
}

#[derive(Debug, Clone)]
pub struct LastHookSnapshot {
    pub run_id: String,
    pub kind: String,
    pub epoch_s: i64,
}

impl DispatcherStats {
    pub fn new(metrics: Arc<Registry>) -> Self {
        Self {
            metrics,
            last_hook: StdMutex::new(None),
        }
    }

    // One-release compat shims. Each delegates to the framework handle
    // so both `snapshot()` and `registry.counter_value(name)` reflect
    // the same value. A follow-up chore removes these wrappers once
    // call sites migrate to the handles directly.

    pub fn inc_hook_events_total(&self) {
        DISPATCHER_HOOK_EVENTS_TOTAL.inc(&self.metrics);
    }
    pub fn inc_dropped_missing_run_id(&self) {
        DISPATCHER_HOOK_EVENTS_DROPPED_MISSING_RUN_ID.inc(&self.metrics);
    }
    pub fn inc_with_transcript_path(&self) {
        DISPATCHER_HOOK_EVENTS_WITH_TRANSCRIPT_PATH.inc(&self.metrics);
    }
    pub fn inc_without_transcript_path(&self) {
        DISPATCHER_HOOK_EVENTS_WITHOUT_TRANSCRIPT_PATH.inc(&self.metrics);
    }
    pub fn inc_persist_updated(&self) {
        DISPATCHER_TRANSCRIPT_PATH_PERSIST_UPDATED.inc(&self.metrics);
    }
    pub fn inc_persist_noop(&self) {
        DISPATCHER_TRANSCRIPT_PATH_PERSIST_NOOP.inc(&self.metrics);
    }
    pub fn inc_persist_row_missing(&self) {
        DISPATCHER_TRANSCRIPT_PATH_PERSIST_ROW_MISSING.inc(&self.metrics);
    }
    pub fn inc_persist_err(&self) {
        DISPATCHER_TRANSCRIPT_PATH_PERSIST_ERR.inc(&self.metrics);
    }
    pub fn inc_persist_from_cache(&self) {
        DISPATCHER_TRANSCRIPT_PATH_PERSIST_FROM_CACHE.inc(&self.metrics);
    }
    pub fn inc_hook_events_for_terminal_execution(&self) {
        DISPATCHER_HOOK_EVENTS_FOR_TERMINAL_EXECUTION.inc(&self.metrics);
    }

    pub fn record_last_hook(&self, run_id: &str, kind: &str) {
        let mut guard = self.last_hook.lock().expect("last_hook mutex poisoned");
        *guard = Some(LastHookSnapshot {
            run_id: run_id.to_owned(),
            kind: kind.to_owned(),
            epoch_s: epoch_now(),
        });
    }

    pub fn last_hook(&self) -> Option<LastHookSnapshot> {
        self.last_hook.lock().expect("last_hook mutex poisoned").clone()
    }

    /// Read-only snapshot of every counter as plain `u64`. Populated
    /// from the framework registry so `snapshot()` and
    /// `registry.counter_value(name)` always agree.
    pub fn snapshot(&self) -> DispatcherStatsSnapshot {
        DispatcherStatsSnapshot {
            hook_events_total: self
                .metrics
                .counter_value(DISPATCHER_HOOK_EVENTS_TOTAL.name())
                .unwrap_or(0),
            hook_events_dropped_missing_run_id: self
                .metrics
                .counter_value(DISPATCHER_HOOK_EVENTS_DROPPED_MISSING_RUN_ID.name())
                .unwrap_or(0),
            hook_events_with_transcript_path_in_payload: self
                .metrics
                .counter_value(DISPATCHER_HOOK_EVENTS_WITH_TRANSCRIPT_PATH.name())
                .unwrap_or(0),
            hook_events_without_transcript_path_in_payload: self
                .metrics
                .counter_value(DISPATCHER_HOOK_EVENTS_WITHOUT_TRANSCRIPT_PATH.name())
                .unwrap_or(0),
            transcript_path_persist_updated: self
                .metrics
                .counter_value(DISPATCHER_TRANSCRIPT_PATH_PERSIST_UPDATED.name())
                .unwrap_or(0),
            transcript_path_persist_noop: self
                .metrics
                .counter_value(DISPATCHER_TRANSCRIPT_PATH_PERSIST_NOOP.name())
                .unwrap_or(0),
            transcript_path_persist_row_missing: self
                .metrics
                .counter_value(DISPATCHER_TRANSCRIPT_PATH_PERSIST_ROW_MISSING.name())
                .unwrap_or(0),
            transcript_path_persist_err: self
                .metrics
                .counter_value(DISPATCHER_TRANSCRIPT_PATH_PERSIST_ERR.name())
                .unwrap_or(0),
            transcript_path_persist_from_cache: self
                .metrics
                .counter_value(DISPATCHER_TRANSCRIPT_PATH_PERSIST_FROM_CACHE.name())
                .unwrap_or(0),
            hook_events_for_terminal_execution: self
                .metrics
                .counter_value(DISPATCHER_HOOK_EVENTS_FOR_TERMINAL_EXECUTION.name())
                .unwrap_or(0),
            last_hook: self.last_hook(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct DispatcherStatsSnapshot {
    pub hook_events_total: u64,
    pub hook_events_dropped_missing_run_id: u64,
    pub hook_events_with_transcript_path_in_payload: u64,
    pub hook_events_without_transcript_path_in_payload: u64,
    pub transcript_path_persist_updated: u64,
    pub transcript_path_persist_noop: u64,
    pub transcript_path_persist_row_missing: u64,
    pub transcript_path_persist_err: u64,
    pub transcript_path_persist_from_cache: u64,
    pub hook_events_for_terminal_execution: u64,
    pub last_hook: Option<LastHookSnapshot>,
}

/// Engine-wide in-memory cache of the most recent `transcript_path`
/// the dispatcher learned for a given `run_id`. Populated whenever a
/// hook event arrives with a non-empty `transcript_path` field; read
/// whenever a hook event arrives WITHOUT one so the dispatcher can
/// still call `set_run_transcript_path_if_unset` with a known-good
/// path.
///
/// This is the structural fix for the failure mode where claude
/// emits `transcript_path` on `SessionStart` / `Stop` but not on
/// `PostToolUse` / `PreToolUse` / `UserPromptSubmit` — without this
/// cache, the dispatcher would skip the persist on every event that
/// happens to lack the field, and if the work_runs row was inserted
/// AFTER the SessionStart fired (the chore's reported reproduction)
/// the persist call from SessionStart was an `UPDATE … WHERE id=?`
/// that affected zero rows. The cache lets the next hook for the
/// same run finally win.
#[derive(Default)]
pub struct TranscriptPathCache {
    inner: StdMutex<HashMap<String, CachedTranscriptPath>>,
}

#[derive(Clone)]
struct CachedTranscriptPath {
    path: String,
    generation: Option<String>,
}

impl TranscriptPathCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Store the path for `run_id` if it's not already cached.
    /// Returns whether the cache was updated (true) or already had a
    /// value (false). Cache is first-writer-wins to match the
    /// idempotency of `set_run_transcript_path_if_unset` — a later
    /// SessionStart/resume must NOT clobber the path the tail
    /// watcher has already opened against the original session.
    pub fn record_if_unset(&self, run_id: &str, path: &str) -> bool {
        let mut guard = self.inner.lock().expect("transcript path cache poisoned");
        if guard.contains_key(run_id) {
            return false;
        }
        guard.insert(
            run_id.to_owned(),
            CachedTranscriptPath {
                path: path.to_owned(),
                generation: None,
            },
        );
        true
    }

    /// Point `run_id` at `path` when `generation` is newer than the one
    /// already cached, so a replaced spoke transcript is not pinned to its
    /// first file. Replaying an older generation does not roll the pointer
    /// back.
    pub fn record_if_newer<E>(
        &self,
        run_id: &str,
        path: &str,
        generation: &str,
        persist: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        let rank = generation_rank(generation);
        let mut guard = self.inner.lock().expect("transcript path cache poisoned");
        if let Some(cached) = guard.get(run_id)
            && let Some(current) = &cached.generation
            && generation_rank(current) >= rank
        {
            return Ok(false);
        }
        persist()?;
        guard.insert(
            run_id.to_owned(),
            CachedTranscriptPath {
                path: path.to_owned(),
                generation: Some(generation.to_owned()),
            },
        );
        Ok(true)
    }

    pub fn get(&self, run_id: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("transcript path cache poisoned")
            .get(run_id)
            .map(|cached| cached.path.clone())
    }

    /// Drop the cache entry for `run_id`. Called when a run is
    /// released so the cache doesn't grow without bound.
    pub fn forget(&self, run_id: &str) {
        self.inner
            .lock()
            .expect("transcript path cache poisoned")
            .remove(run_id);
    }

    pub fn len(&self) -> usize {
        self.inner.lock().expect("transcript path cache poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn generation_rank(generation: &str) -> (u64, u64) {
    let mut parts = generation.split('-');
    let incarnation = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    let cursor = parts.next().and_then(|part| part.parse().ok()).unwrap_or(0);
    (incarnation, cursor)
}

fn trigger_kind(t: &Trigger) -> &'static str {
    match t {
        Trigger::Stop => "stop",
        Trigger::PostToolUse => "post_tool_use",
        Trigger::ActivityChanged(_) => "activity_changed",
        Trigger::Shutdown => "shutdown",
    }
}

/// Default PostToolUse counter modulus before a refresh is requested.
const POST_TOOL_USE_K: u32 = 5;

/// Lower bound on the gap between successful summarizer calls per
/// slot.
const SUCCESS_COOLDOWN: Duration = Duration::from_secs(15);

/// Wall-clock cap on how long a slot can sit in `Working` without
/// a refresh.
const WORKING_TIMER_FLOOR: Duration = Duration::from_secs(60);

/// After this much time in `Idle`, clear the prior `live_status`.
const IDLE_CLEAR_AFTER: Duration = Duration::from_secs(30);

/// Cap on the number of transcript JSONL entries the per-slot loop
/// keeps buffered between ticks. The summarizer module trims further
/// to its input-byte cap, but we'd rather not let a chatty worker
/// grow this vector unboundedly.
const TRANSCRIPT_BUFFER_CAP: usize = 60;

/// Trigger sent into a per-slot task from the events dispatcher (and
/// from the manager itself for lifecycle bookkeeping).
#[derive(Debug, Clone)]
pub enum Trigger {
    /// A Stop hook arrived. Refresh on the next allowed slot.
    Stop,
    /// A PostToolUse hook arrived. The task counts these and refreshes
    /// every Kth one.
    PostToolUse,
    /// Activity transitioned to a new state. The task may write a
    /// literal label directly (`Errored`, `WaitingForInput`) without
    /// calling the model, or schedule a clear after `Idle` settles.
    ActivityChanged(WorkerActivity),
    /// Manager-initiated shutdown for this slot.
    Shutdown,
}

/// Trait the per-slot task uses to broadcast registry changes. In
/// production this is `Arc<ServerState>`; tests use a counting stub.
#[async_trait]
pub trait LiveStatusBroadcaster: Send + Sync {
    async fn broadcast_live_worker_states(&self);
}

/// Trait the per-slot task uses to resolve the transcript path for a
/// run. In production this hits `WorkDb`; tests use an in-memory map.
#[async_trait]
pub trait TranscriptPathResolver: Send + Sync {
    async fn transcript_path(&self, run_id: &str) -> Option<PathBuf>;

    /// Rechecked before every poll; errors suspend even an already-open tail.
    async fn transcript_read_limit(&self, _path: &std::path::Path) -> Result<u64, String> {
        Ok(u64::MAX)
    }

    /// Check process/session liveness before reading a cached transcript.
    ///
    /// Default is [`WorkerRefreshPermit::Refresh`]. Production consults
    /// [`crate::worker_refresh_liveness::evaluate_with_observer`] once per call; the
    /// per-slot loop reuses that permit for the pre-model gates in a cycle
    /// and re-checks only before publishing a model response. Confirmed
    /// death parks the loop until a later Alive inspection or re-adoption.
    async fn worker_can_refresh(&self, _run_id: &str) -> WorkerRefreshPermit {
        WorkerRefreshPermit::Refresh
    }

    /// Trusted directory the transcript path must stay inside. Spoke runs
    /// return the hub custody directory for the run so Codex and Grok tails
    /// open the copy the hub holds rather than a local driver home that does
    /// not exist for a remote worker. `None` uses the driver's own root.
    async fn transcript_containment_root(&self, _run_id: &str) -> Option<PathBuf> {
        None
    }
}

/// Per-slot handle stored on the manager. Dropping the sender closes
/// the channel; the task receives `None` from `recv()` and exits.
struct SlotHandle {
    run_id: String,
    sender: mpsc::UnboundedSender<Trigger>,
    join: Option<JoinHandle<()>>,
}

/// The execution-specific half of a live-status slot.
///
/// Keeping the run id and its resolved driver together prevents callers from
/// accidentally pairing a transcript with the engine's default driver.
pub struct LiveStatusRun {
    pub run_id: String,
    pub driver: Arc<dyn AgentDriver>,
}

impl LiveStatusRun {
    pub fn new(run_id: impl Into<String>, driver: Arc<dyn AgentDriver>) -> Self {
        Self {
            run_id: run_id.into(),
            driver,
        }
    }
}

/// Configuration captured at slot start. Carried by value into the
/// task so the manager can drop the entry on `stop_slot` without
/// waiting for the task.
struct SlotConfig {
    slot_id: u8,
    run_id: String,
    driver: Arc<dyn AgentDriver>,
    /// Where this slot's summarizer calls go. Held instead of a bare API key:
    /// the provider owns endpoint, model *and* credential together, and is
    /// chosen independently of the work item's driver.
    utility: Arc<dyn UtilityModel>,
    registry: Arc<LiveWorkerStateRegistry>,
    broadcaster: Arc<dyn LiveStatusBroadcaster>,
    resolver: Arc<dyn TranscriptPathResolver>,
    disabled: Arc<DisabledSlots>,
    debug_store: Arc<LiveStatusDebugStore>,
}

/// Shared, lock-protected list of slots whose summarizer has been
/// manually disabled by the human (Q9 per-worker toggle). The manager
/// reads it whenever it considers a refresh; a frontend RPC mutates
/// it. Holding the slot in here makes the running per-slot task skip
/// the model call and clear its existing `live_status`. Persistence
/// is handled by the engine layer (metadata KV) and threaded through
/// `LiveStatusManager::set_initial_disabled_slots` at startup.
#[derive(Default)]
pub struct DisabledSlots(StdMutex<HashSet<u8>>);

impl DisabledSlots {
    pub fn is_disabled(&self, slot_id: u8) -> bool {
        self.0.lock().expect("disabled-slots mutex poisoned").contains(&slot_id)
    }

    fn set(&self, slot_id: u8, disabled: bool) -> bool {
        let mut guard = self.0.lock().expect("disabled-slots mutex poisoned");
        if disabled {
            guard.insert(slot_id)
        } else {
            guard.remove(&slot_id)
        }
    }

    fn snapshot(&self) -> Vec<u8> {
        let mut v: Vec<u8> = self
            .0
            .lock()
            .expect("disabled-slots mutex poisoned")
            .iter()
            .copied()
            .collect();
        v.sort_unstable();
        v
    }

    fn load(&self, slots: impl IntoIterator<Item = u8>) {
        let mut guard = self.0.lock().expect("disabled-slots mutex poisoned");
        guard.clear();
        guard.extend(slots);
    }
}

pub struct LiveStatusManager {
    slots: StdMutex<HashMap<u8, SlotHandle>>,
    disabled: Arc<DisabledSlots>,
    debug_store: Arc<LiveStatusDebugStore>,
}

impl Default for LiveStatusManager {
    fn default() -> Self {
        Self {
            slots: StdMutex::new(HashMap::new()),
            disabled: Arc::new(DisabledSlots::default()),
            debug_store: Arc::new(LiveStatusDebugStore::default()),
        }
    }
}

impl LiveStatusManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Shared handle to the disabled-slot set, used by the engine's
    /// frontend RPC handler to mutate the toggle without taking the
    /// manager's slots mutex. The set is also passed into every
    /// per-slot task so the task can consult it on each refresh.
    pub fn disabled_slots(&self) -> Arc<DisabledSlots> {
        self.disabled.clone()
    }

    /// Seed the disabled set from persisted engine state at startup.
    /// Replaces the current set wholesale — callers should pass the
    /// full list from the metadata KV.
    pub fn set_initial_disabled_slots(&self, slot_ids: impl IntoIterator<Item = u8>) {
        self.disabled.load(slot_ids);
    }

    /// Flip the disabled state for `slot_id`. Returns the new state
    /// so callers can persist a delta. If `enabled` is false the
    /// running task picks the change up on its next tick — see
    /// the disable-arm in [`run_slot_loop`].
    pub fn set_enabled(&self, slot_id: u8, enabled: bool) -> bool {
        let changed = self.disabled.set(slot_id, !enabled);
        if changed {
            // Wake the per-slot task so a freshly-enabled slot
            // catches up immediately and a freshly-disabled one
            // clears its prior status without waiting for the next
            // hook event.
            self.notify(slot_id, Trigger::PostToolUse);
        }
        enabled
    }

    /// Snapshot of slot ids currently disabled. Used for the
    /// `ListLiveStatusDisabledSlots` RPC and for persistence in the
    /// metadata KV.
    pub fn disabled_snapshot(&self) -> Vec<u8> {
        self.disabled.snapshot()
    }

    /// Shared handle to the diagnostic store. The `live-status debug`
    /// RPC handler reads this; per-slot tasks already hold their own
    /// clone via `SlotConfig`.
    pub fn debug_store(&self) -> Arc<LiveStatusDebugStore> {
        self.debug_store.clone()
    }

    /// Slot ids currently running a per-slot task. Distinct from
    /// `disabled_snapshot()` — a slot can have a running task that is
    /// also disabled, and both pieces of information are surfaced
    /// separately in the debug verb.
    pub fn active_slot_ids(&self) -> Vec<u8> {
        let mut v: Vec<u8> = self
            .slots
            .lock()
            .expect("manager mutex poisoned")
            .keys()
            .copied()
            .collect();
        v.sort_unstable();
        v
    }

    /// Spawn (or replace) the per-slot task. Idempotent in the
    /// re-spawn case: a slot whose prior task is still alive gets
    /// torn down first so we never have two summarizer loops racing
    /// against the same slot.
    pub fn start_slot(
        &self,
        slot_id: u8,
        run: LiveStatusRun,
        utility: Arc<dyn UtilityModel>,
        registry: Arc<LiveWorkerStateRegistry>,
        broadcaster: Arc<dyn LiveStatusBroadcaster>,
        resolver: Arc<dyn TranscriptPathResolver>,
    ) {
        self.stop_slot(slot_id);
        let LiveStatusRun { run_id, driver } = run;
        tracing::info!(
            slot_id,
            run_id = %run_id,
            driver = driver.descriptor().name,
            utility_provider = utility.provider_id(),
            "live_status: start_slot — spawning per-slot summarizer task",
        );
        let (sender, receiver) = mpsc::unbounded_channel();
        // Re-adoption retains the registry's activity and summary, but replaces
        // this task. Seed it while installing the channel: an already Working
        // worker need not emit another activity transition for the whole turn.
        // Hold the manager lock through installation so a newer notification
        // cannot be delivered ahead of this snapshot (or dropped in the gap).
        let mut guard = self.slots.lock().expect("manager mutex poisoned");
        if let Some(state) = registry.get(slot_id).filter(|state| state.run_id == run_id) {
            let _ = sender.send(Trigger::ActivityChanged(state.activity));
        }
        // Reset the diagnostic snapshot for this slot — the prior
        // entry, if any, belongs to a previous run that just
        // released. The disabled flag is sticky across re-spawns so
        // it gets read from the live set on first iteration.
        self.debug_store.update(slot_id, |snap| {
            *snap = SlotDebugSnapshot {
                disabled: self.disabled.is_disabled(slot_id),
                ..SlotDebugSnapshot::default()
            };
        });
        let cfg = SlotConfig {
            slot_id,
            run_id: run_id.clone(),
            driver,
            utility,
            registry,
            broadcaster,
            resolver,
            disabled: self.disabled.clone(),
            debug_store: self.debug_store.clone(),
        };
        let join = boss_task_scope::spawn(run_slot_loop(cfg, receiver));
        guard.insert(
            slot_id,
            SlotHandle {
                run_id,
                sender,
                join: Some(join),
            },
        );
    }

    /// Send `Shutdown` to the slot's task (if any). The task will
    /// drain any queued triggers, then exit. Caller does not wait —
    /// the JoinHandle is dropped on the floor so a stuck summarizer
    /// HTTP call cannot block `release_worker_pane`.
    pub fn stop_slot(&self, slot_id: u8) {
        self.stop_matching_slot(slot_id, None);
    }

    /// Stop only the summarizer belonging to this execution.
    pub fn stop_slot_for_run(&self, slot_id: u8, run_id: &str) {
        self.stop_matching_slot(slot_id, Some(run_id));
    }

    fn stop_matching_slot(&self, slot_id: u8, run_id: Option<&str>) {
        let mut slots = self.slots.lock().expect("manager mutex poisoned");
        if run_id.is_some_and(|run_id| slots.get(&slot_id).is_some_and(|h| h.run_id != run_id)) {
            return;
        }
        let handle = slots.remove(&slot_id);
        if let Some(mut h) = handle {
            tracing::info!(slot_id, "live_status: stop_slot — tearing down per-slot task");
            // Best-effort: send Shutdown, then drop the sender so the
            // receiver returns None even if the task was holding the
            // sleep at the time.
            let _ = h.sender.send(Trigger::Shutdown);
            drop(h.sender);
            // The JoinHandle is moved out so dropping `h` doesn't
            // implicitly abort the task. We deliberately don't await
            // it: a wedged Anthropic call must not block the release
            // path.
            let _ = h.join.take();
            self.debug_store.forget(slot_id);
        }
    }

    /// Forward `trigger` to the task running `slot_id`. Returns
    /// `true` if the trigger was delivered, `false` if no task is
    /// running for that slot.
    ///
    /// A drop here used to be silent — one of the suspected silent-
    /// failure modes the chore exists to surface. Now we log every
    /// drop at `warn` with the slot/trigger so a hook event that
    /// races ahead of `start_slot` (or arrives after `stop_slot`) is
    /// visible in engine stderr.
    pub fn notify(&self, slot_id: u8, trigger: Trigger) -> bool {
        let kind = trigger_kind(&trigger);
        let guard = self.slots.lock().expect("manager mutex poisoned");
        let Some(handle) = guard.get(&slot_id) else {
            tracing::warn!(
                slot_id,
                trigger = kind,
                "live_status: notify dropped — no per-slot task running for this slot",
            );
            return false;
        };
        let sent = handle.sender.send(trigger).is_ok();
        if !sent {
            tracing::warn!(
                slot_id,
                trigger = kind,
                "live_status: notify dropped — receiver closed (slot task already exiting)",
            );
        }
        sent
    }

    /// True iff the manager currently has a task for `slot_id`. Used
    /// by tests; the production dispatcher just calls [`Self::notify`]
    /// and lets a missing slot fall through.
    #[cfg(any(test, feature = "test-support"))]
    pub fn has_slot(&self, slot_id: u8) -> bool {
        self.__fixture_has_slot(slot_id)
    }

    /// Observe only slot membership through the test-only facade.
    #[doc(hidden)]
    #[doc(alias = "fixture_control")]
    pub fn __fixture_has_slot(&self, slot_id: u8) -> bool {
        self.slots
            .lock()
            .expect("manager mutex poisoned")
            .contains_key(&slot_id)
    }
}

/// Route freshly-polled transcript lines through the run's driver before
/// they reach the redaction/summarizer pipeline. Pulled out of
/// `run_slot_loop` so the wiring itself — not just
/// `AgentDriver::normalize_transcript_entry` in isolation — has test
/// coverage. The recovery sweep uses this same two-tier selection
/// (`transcript_session()` when the driver correlates rows, else the
/// per-row `normalize_transcript_entry`) so a pin change cannot fork
/// the dialect used to read a running worker's native transcript.
pub fn normalize_lines(
    driver: &dyn AgentDriver,
    session: &mut Option<Box<dyn TranscriptSessionNormalizer>>,
    lines: Vec<Value>,
) -> Vec<Value> {
    lines
        .into_iter()
        .map(|raw| match session.as_mut() {
            Some(session) => session.normalize_transcript_entry(raw),
            None => driver.normalize_transcript_entry(raw),
        })
        .collect()
}

fn progressive_assistant_block_id(entry: &Value) -> Option<&str> {
    if entry.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    entry
        .get("content")
        .and_then(Value::as_array)
        .filter(|blocks| blocks.len() == 1)
        .and_then(|blocks| blocks.first())
        .filter(|block| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("tool_use" | "text" | "thinking")
            )
        })
        .and_then(|block| block.get("id"))
        .and_then(Value::as_str)
}

fn ingest_transcript_generation(
    driver: &dyn AgentDriver,
    session: &mut Option<Box<dyn TranscriptSessionNormalizer>>,
    buffer: &mut Vec<Value>,
    generation: &mut u64,
    next_generation: u64,
    lines: Vec<Value>,
) {
    if *generation != next_generation {
        *session = driver.transcript_session();
        buffer.clear();
        *generation = next_generation;
    }
    for entry in normalize_lines(driver, session, lines) {
        if let Some(id) = progressive_assistant_block_id(&entry)
            && let Some(existing) = buffer
                .iter_mut()
                .rev()
                .find(|prev| progressive_assistant_block_id(prev) == Some(id))
        {
            *existing = entry;
            continue;
        }
        buffer.push(entry);
    }
}

fn start_transcript_tail(
    driver: &dyn AgentDriver,
    run_id: &str,
    path: PathBuf,
    resolver_root: Option<PathBuf>,
) -> Result<TranscriptTail, String> {
    let root = match resolver_root {
        Some(root) => Some(root),
        None => driver
            .transcript_containment_root(run_id)
            .map_err(|err| format!("{err:#}"))?,
    };
    match root {
        Some(root) => TranscriptTail::new_contained(path, root).map_err(|err| err.to_string()),
        None => Ok(TranscriptTail::new(path)),
    }
}

/// Per-slot loop body. Receives triggers on `rx`, runs the
/// summarizer when appropriate, and writes the result back into the
/// registry + broadcasts.
///
/// Internal state:
///
/// - `transcript_buffer` — accumulated JSONL entries from the
///   transcript tail since startup. Bounded by `TRANSCRIPT_BUFFER_CAP`.
/// - `post_tool_use_count` — modulo `POST_TOOL_USE_K`.
/// - `last_success_at` — wall-clock of the last successful set;
///   summary calls inside `SUCCESS_COOLDOWN` of this are coalesced.
/// - `last_refresh_attempt` — wall-clock of the last summarizer
///   attempt (success, failure, or empty transcript). The Working
///   timer floor is measured from this instant.
/// - `last_activity` — the most recent activity we've been told about.
/// - `in_flight` — true while a summarizer HTTP call is outstanding.
async fn run_slot_loop(cfg: SlotConfig, mut rx: mpsc::UnboundedReceiver<Trigger>) {
    let SlotConfig {
        slot_id,
        run_id,
        driver,
        utility,
        registry,
        broadcaster,
        resolver,
        disabled,
        debug_store,
    } = cfg;
    let mut tail: Option<TranscriptTail> = None;
    let mut last_path_lookup: Option<Instant> = None;
    let mut tailed_path: Option<PathBuf> = None;
    let mut transcript_generation = 0;
    let mut transcript_session = driver.transcript_session();
    let mut transcript_buffer: Vec<Value> = Vec::new();
    let mut post_tool_use_count: u32 = 0;
    let mut last_success_at: Option<Instant> = None;
    // Pin the floor to an attempt, including an empty transcript or failure.
    // Unrelated hooks must not restart it before the first success, and a
    // failed refresh must not leave an expired deadline spinning every 50ms.
    let mut last_refresh_attempt = Instant::now();
    let mut last_activity = WorkerActivity::Spawning;
    let mut idle_since: Option<Instant> = None;
    // A timer wake whose liveness check said `SkipThisCycle` leaves the
    // activity deadline expired; without this the next wake clamps to 50ms
    // and re-probes tmux and the durable PID in a hot loop. Real triggers
    // still pre-empt the sleep.
    let mut skip_retry_at: Option<Instant> = None;

    loop {
        let now = Instant::now();
        let mut timer_remaining = compute_timer_delay(last_activity, Some(last_refresh_attempt), idle_since, now);
        if let Some(retry_at) = skip_retry_at {
            timer_remaining = timer_remaining.max(retry_at.saturating_duration_since(now));
        }
        let (trigger, synthetic) = tokio::select! {
            t = rx.recv() => match t {
                Some(t) => (t, false),
                None => return,
            },
            _ = tokio::time::sleep(timer_remaining) => (Trigger::PostToolUse, true),
        };

        let Some(state) = registry.get(slot_id).filter(|state| state.run_id == run_id) else {
            return;
        };
        // One inspection per wake: the three call sites below reuse this
        // permit so a cycle does not spawn three tmux probes. Confirmed
        // death still stops the loop; inferred death with a live PID skips
        // the refresh without teardown.
        let permit = resolver.worker_can_refresh(&run_id).await;
        if permit == WorkerRefreshPermit::Stop {
            // Confirmed death: stop refreshing, keep the task so a later
            // Alive inspection or same-run re-adoption can unpark it.
            last_activity = WorkerActivity::Terminated;
            continue;
        }
        if state.activity == WorkerActivity::Terminated {
            // A driver SessionEnd can precede a resumed hook. Park until a
            // new activity event, unless this inspection just revived the
            // slot (session reappeared / PID still live).
            if permit != WorkerRefreshPermit::Refresh {
                last_activity = WorkerActivity::Terminated;
                continue;
            }
            last_activity = registry
                .get(slot_id)
                .map(|state| state.activity)
                .unwrap_or(WorkerActivity::Terminated);
            if last_activity == WorkerActivity::Terminated {
                continue;
            }
            idle_since = (last_activity == WorkerActivity::Idle).then(Instant::now);
        } else if last_activity == WorkerActivity::Terminated {
            // Parked on a Stop permit, but another path (sweep `Alive` arm,
            // same-run re-adoption) restored the registry without sending
            // this loop a transition. Resync from the registry on every
            // wake so a worker that is visibly running again un-parks.
            last_activity = state.activity;
            idle_since = (last_activity == WorkerActivity::Idle).then(Instant::now);
        }

        let kind = trigger_kind(&trigger);
        tracing::debug!(
            slot_id,
            trigger = kind,
            synthetic,
            activity = last_activity.as_str(),
            "live_status: slot loop received trigger",
        );
        let now_epoch = epoch_now();
        debug_store.update(slot_id, |snap| {
            snap.last_trigger_kind = Some(kind.to_owned());
            snap.last_trigger_at_epoch_s = Some(now_epoch);
            if synthetic {
                snap.last_synthetic_trigger_at_epoch_s = Some(now_epoch);
            } else {
                snap.last_real_trigger_kind = Some(kind.to_owned());
                snap.last_real_trigger_at_epoch_s = Some(now_epoch);
            }
        });

        // Literal status transitions also write live_status_at; they need
        // the same liveness check as model-generated summaries.
        if matches!(
            trigger,
            Trigger::ActivityChanged(
                WorkerActivity::Errored
                    | WorkerActivity::WaitingForInput
                    | WorkerActivity::WaitingOnWork
                    | WorkerActivity::WaitOverdue
            )
        ) && permit != WorkerRefreshPermit::Refresh
        {
            continue;
        }

        match trigger {
            Trigger::Shutdown => return,
            Trigger::ActivityChanged(new_activity) => {
                last_activity = new_activity;
                idle_since = match new_activity {
                    WorkerActivity::Idle => Some(Instant::now()),
                    _ => None,
                };
                if permit == WorkerRefreshPermit::Refresh {
                    let prior = registry.get(slot_id).and_then(|s| s.live_status);
                    let subtitle = live_status::activity_subtitle(new_activity, prior.as_deref());
                    if subtitle != prior && registry.set_live_status(slot_id, subtitle) {
                        broadcaster.broadcast_live_worker_states().await;
                    }
                }
                match new_activity {
                    WorkerActivity::Errored => {
                        if registry.set_live_status(slot_id, Some(live_status::ERRORED_LITERAL.to_owned())) {
                            broadcaster.broadcast_live_worker_states().await;
                        }
                        continue;
                    }
                    WorkerActivity::WaitingForInput | WorkerActivity::WaitingOnWork | WorkerActivity::WaitOverdue => {
                        continue;
                    }
                    WorkerActivity::Spawning | WorkerActivity::Terminated => {
                        // No refresh, and (for Terminated) the manager
                        // will tear us down momentarily.
                        continue;
                    }
                    WorkerActivity::Working | WorkerActivity::Idle => {
                        // Fall through to the refresh path below.
                    }
                }
            }
            Trigger::Stop => {
                // No filter — Stop is the cleanest refresh boundary.
            }
            Trigger::PostToolUse => {
                // Synthetic timer ticks are the refresh floor, not tool
                // calls: they bypass the every-POST_TOOL_USE_K filter so a
                // worker with sparse or no PostToolUse hooks still
                // refreshes every WORKING_TIMER_FLOOR.
                if !synthetic {
                    post_tool_use_count = post_tool_use_count.wrapping_add(1);
                    if !post_tool_use_count.is_multiple_of(POST_TOOL_USE_K) {
                        continue;
                    }
                }
            }
        }

        // Quiet states never refresh.
        if matches!(last_activity, WorkerActivity::Spawning | WorkerActivity::Terminated) {
            tracing::debug!(
                slot_id,
                activity = last_activity.as_str(),
                "live_status: skip — quiet activity state",
            );
            continue;
        }

        if permit != WorkerRefreshPermit::Refresh {
            if synthetic {
                skip_retry_at = Some(Instant::now() + WORKING_TIMER_FLOOR);
            }
            continue;
        }
        skip_retry_at = None;

        last_refresh_attempt = Instant::now();

        // Per-slot off-switch (Q9). When the human has disabled this
        // slot, drop any prior `live_status` (so the UI falls back to
        // pane_summary) and skip the model call until the toggle
        // flips back on. The toggle flip itself sends a wake-up
        // trigger so this branch fires within a tick of the change.
        let disabled_now = disabled.is_disabled(slot_id);
        debug_store.update(slot_id, |snap| {
            snap.disabled = disabled_now;
        });
        if disabled_now {
            tracing::info!(slot_id, "live_status: skip — slot disabled by per-slot toggle",);
            if registry.set_live_status(slot_id, None) {
                broadcaster.broadcast_live_worker_states().await;
            }
            continue;
        }

        // Idle-clear: if we've been idle longer than IDLE_CLEAR_AFTER
        // and a prior `live_status` is still set, drop it.
        if last_activity == WorkerActivity::Idle
            && let Some(idle_at) = idle_since
            && idle_at.elapsed() >= IDLE_CLEAR_AFTER
        {
            tracing::info!(
                slot_id,
                idle_for_s = idle_at.elapsed().as_secs(),
                "live_status: clearing live_status — idle grace expired",
            );
            if registry.set_live_status(slot_id, None) {
                broadcaster.broadcast_live_worker_states().await;
            }
            idle_since = None;
            continue;
        }
        // Within the 30s grace — fall through and let the summary
        // path describe the last action before settling.

        // Rate limit. The single-task design ensures only one
        // summarize call is outstanding at a time — the channel
        // accumulates triggers during the `await`, and the loop
        // services them after each call.
        if let Some(at) = last_success_at {
            let elapsed = at.elapsed();
            if elapsed < SUCCESS_COOLDOWN {
                tracing::debug!(
                    slot_id,
                    cooldown_remaining_ms = SUCCESS_COOLDOWN.saturating_sub(elapsed).as_millis() as u64,
                    "live_status: skip — within success cooldown",
                );
                continue;
            }
        }

        // Resolve the transcript path lazily, and again when a newer
        // generation attaches so the tail is not stuck on a closed file.
        let resolved = if tail.is_none() || last_path_lookup.is_none_or(|at| at.elapsed() >= SUCCESS_COOLDOWN) {
            last_path_lookup = Some(Instant::now());
            resolver.transcript_path(&run_id).await.or_else(|| tailed_path.clone())
        } else {
            tailed_path.clone()
        };
        if tailed_path.as_ref() != resolved.as_ref() {
            match resolved {
                Some(path) => {
                    let path_str = path.display().to_string();
                    tracing::info!(
                        slot_id,
                        run_id = %run_id,
                        transcript_path = %path_str,
                        "live_status: resolved transcript path; tail started",
                    );
                    debug_store.update(slot_id, |snap| {
                        snap.transcript_path = Some(path_str);
                    });
                    let containment = resolver.transcript_containment_root(&run_id).await;
                    match start_transcript_tail(driver.as_ref(), &run_id, path.clone(), containment) {
                        Ok(started) => {
                            tail = Some(started);
                            tailed_path = Some(path);
                            transcript_buffer.clear();
                        }
                        Err(err) => {
                            tracing::warn!(
                                slot_id,
                                run_id = %run_id,
                                %err,
                                "live_status: transcript path failed driver containment policy",
                            );
                            continue;
                        }
                    }
                }
                None => {
                    tracing::info!(
                        slot_id,
                        run_id = %run_id,
                        "live_status: skip — no transcript path yet (work_runs row has NULL)",
                    );
                    continue;
                }
            }
        }

        // Pull any new transcript content into the buffer.
        let mut new_lines_count = 0usize;
        if let Some(t) = tail.as_mut() {
            let limit = match resolver.transcript_read_limit(t.path()).await {
                Ok(limit) => limit,
                Err(error) => {
                    transcript_buffer.clear();
                    tracing::warn!(%error, "live_status: transcript unavailable");
                    continue;
                }
            };
            match t.poll_through(limit).await {
                Ok(new_lines) => {
                    new_lines_count = new_lines.len();
                    // Normalise through the run's driver before anything
                    // downstream (redaction, summarisation) sees the entry.
                    ingest_transcript_generation(
                        driver.as_ref(),
                        &mut transcript_session,
                        &mut transcript_buffer,
                        &mut transcript_generation,
                        t.generation(),
                        new_lines,
                    );
                }
                Err(err) => {
                    tracing::warn!(slot_id, ?err, "live_status: transcript tail error");
                }
            }
        }
        if transcript_buffer.len() > TRANSCRIPT_BUFFER_CAP {
            let drop_n = transcript_buffer.len() - TRANSCRIPT_BUFFER_CAP;
            transcript_buffer.drain(0..drop_n);
        }
        if transcript_buffer.is_empty() {
            debug_store.update(slot_id, |snap| snap.empty_transcript_polls += 1);
            tracing::debug!(slot_id, "live_status: skip — transcript buffer empty after poll",);
            continue;
        }

        // Pre-compute the redacted payload bytes for the debug store
        // — we'd rather pay this cost twice on the rare diagnostic
        // path than thread the byte count out of the summarizer's
        // private helper.
        let redacted_bytes = live_status::redact_and_assemble(&transcript_buffer).len();
        debug_store.update(slot_id, |snap| {
            snap.last_redacted_bytes = Some(redacted_bytes);
        });
        tracing::debug!(
            slot_id,
            buffer_lines = transcript_buffer.len(),
            new_lines = new_lines_count,
            redacted_bytes,
            "live_status: calling summarizer",
        );

        // A live-status run id is the execution id (see `TranscriptPathResolver`).
        let attribution = UtilityAttribution::for_execution(run_id.as_str());
        let outcome = live_status::summarize_transcript(utility.as_ref(), &attribution, &transcript_buffer).await;

        // Always update the debug store with the outcome so the
        // verb can show "last attempt" even when the loop keeps
        // retrying the same failure.
        let outcome_tag = outcome.tag().to_owned();
        let outcome_detail = outcome.detail();
        let now_epoch = epoch_now();
        debug_store.update(slot_id, |snap| {
            snap.last_outcome_tag = Some(outcome_tag.clone());
            snap.last_outcome_detail = Some(outcome_detail.clone());
            snap.last_outcome_at_epoch_s = Some(now_epoch);
        });
        tracing::info!(
            slot_id,
            outcome = %outcome_tag,
            detail = %outcome_detail,
            "live_status: summarizer outcome",
        );

        match outcome {
            SummarizerOutcome::Success(text) => {
                if let Some(t) = tail.as_ref()
                    && resolver.transcript_read_limit(t.path()).await.is_err()
                {
                    transcript_buffer.clear();
                    continue;
                }
                let prior = registry.get(slot_id).and_then(|s| s.live_status);
                let transition = match (&prior, &Some(text.clone())) {
                    (None, Some(_)) => "none->some",
                    (Some(p), Some(t)) if p == t => "some->some_same",
                    (Some(_), Some(_)) => "some->some_diff",
                    _ => "noop",
                };
                tracing::info!(
                    slot_id,
                    transition,
                    summary_prefix = %text.chars().take(80).collect::<String>(),
                    "live_status: set_live_status broadcasting",
                );
                let preview: String = text.chars().take(80).collect();
                debug_store.update(slot_id, |snap| {
                    snap.last_success_at_epoch_s = Some(now_epoch);
                    snap.last_success_text = Some(preview);
                });
                match resolver.worker_can_refresh(&run_id).await {
                    WorkerRefreshPermit::Stop => {
                        last_activity = WorkerActivity::Terminated;
                        continue;
                    }
                    WorkerRefreshPermit::SkipThisCycle => {}
                    WorkerRefreshPermit::Refresh
                        if registry.get(slot_id).is_some_and(|state| state.run_id == run_id)
                            && registry.set_live_status(slot_id, Some(text)) =>
                    {
                        broadcaster.broadcast_live_worker_states().await;
                    }
                    WorkerRefreshPermit::Refresh => {}
                }
                last_success_at = Some(Instant::now());
            }
            // On any failure, do not advance last_success_at so the
            // staleness UI sees the stamp freeze. Retries come from the
            // next eligible event or from the Working timer floor
            // measured from last_refresh_attempt. The outcome is
            // already in the debug store + tracing above.
            // `InsufficientInput` and `MalformedReply` belong here too: the
            // model's own "I can't tell" is an engine error (already
            // logged at `error` with its cause by the summarizer), never a
            // sentence for the card.
            SummarizerOutcome::NoApiKey(_)
            | SummarizerOutcome::EmptyAfterRedaction
            | SummarizerOutcome::ApiError { .. }
            | SummarizerOutcome::Transport(_)
            | SummarizerOutcome::PostFilterDropped
            | SummarizerOutcome::InsufficientInput { .. }
            | SummarizerOutcome::MalformedReply(_)
            | SummarizerOutcome::Unavailable { .. } => {}
        }
    }
}

/// Decide how long until the next forced tick on the slot loop.
///
/// - `Working` → fire at the pinned attempt deadline, including when the
///   last attempt found no transcript or failed. The success cooldown is
///   enforced separately before making a model call.
/// - `Idle` with the grace period running → fire when the grace
///   would expire so the clear-on-30s rule lands without waiting for
///   another hook.
/// - Any other state → effectively park (we wait on the channel
///   only); 1 hour is far longer than any real workflow window and
///   any hook event will pre-empt the sleep.
fn compute_timer_delay(
    activity: WorkerActivity,
    last_refresh_attempt: Option<Instant>,
    idle_since: Option<Instant>,
    now: Instant,
) -> Duration {
    match activity {
        WorkerActivity::Working => {
            let elapsed = last_refresh_attempt
                .map(|t| now.saturating_duration_since(t))
                .unwrap_or(Duration::ZERO);
            WORKING_TIMER_FLOOR
                .saturating_sub(elapsed)
                .max(Duration::from_millis(50))
        }
        WorkerActivity::Idle => {
            if let Some(t) = idle_since {
                IDLE_CLEAR_AFTER
                    .saturating_sub(now.saturating_duration_since(t))
                    .max(Duration::from_millis(50))
            } else {
                Duration::from_secs(3_600)
            }
        }
        _ => Duration::from_secs(3_600),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex as TokioMutex;

    use async_trait::async_trait;
    use boss_engine_driver::test_support::codex_homes_override;
    use boss_engine_driver::{
        CapabilitySet, DriverDescriptor, PermissionArtifacts, PermissionInput, ProgressFidelity, ProgressIngress,
        ProgressObservationConfig, SpawnPlan, SpawnRequest, ToolUseInterceptionConfig, ToolUseInterceptionWiring,
        TurnEnd, WorkerErrorClass,
    };
    use boss_engine_structured_output::StructuredOutputKind;
    use boss_engine_structured_output::fallback::FallbackCandidate;
    use boss_protocol::{NormalizeError, WorkerEvent};
    use std::path::Path;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A provider that resolves no credential, so a slot loop reaches
    /// `SummarizerOutcome::NoApiKey` and never issues a network call — the
    /// exact behaviour these tests relied on when the slot took a `None` key.
    fn keyless_utility() -> Arc<dyn UtilityModel> {
        Arc::new(boss_engine_utility_model::AnthropicUtilityModel::from_lookup(
            None,
            |_| None,
        ))
    }

    fn claude_driver() -> Arc<dyn AgentDriver> {
        Arc::new(boss_engine_driver::ClaudeDriver)
    }

    fn live_run(run_id: &str) -> LiveStatusRun {
        LiveStatusRun::new(run_id, claude_driver())
    }

    /// Stub driver whose `normalize_transcript_entry` rewrites a marker
    /// field, so `normalize_lines` tests can assert the wiring actually
    /// routes lines through the driver rather than passing them through
    /// untouched. Every other method is unreachable from these tests.
    struct MarkingDriver;

    #[async_trait]
    impl AgentDriver for MarkingDriver {
        fn descriptor(&self) -> &DriverDescriptor {
            unimplemented!()
        }
        fn capabilities(&self) -> CapabilitySet {
            unimplemented!()
        }
        fn spawn_invocation(&self, _: SpawnRequest<'_>) -> SpawnPlan {
            unimplemented!()
        }
        async fn provision_workspace(
            &self,
            _: &Path,
            _: &str,
            _: &str,
        ) -> anyhow::Result<Option<boss_engine_driver::DriverRuntimeState>> {
            unimplemented!()
        }
        async fn teardown_workspace(
            &self,
            _: Option<&Path>,
            _: &str,
            _: Option<&boss_engine_driver::DriverRuntimeState>,
        ) -> anyhow::Result<()> {
            unimplemented!()
        }
        async fn write_permission_config(&self, _: &PermissionInput, _: &Path) -> anyhow::Result<PermissionArtifacts> {
            unimplemented!()
        }
        fn progress_fidelity(&self) -> ProgressFidelity {
            unimplemented!()
        }
        fn progress_ingress_kind(&self) -> boss_engine_driver::ProgressIngressKind {
            boss_engine_driver::ProgressIngressKind::HookCallback
        }
        fn progress_observation_wiring(&self, _: &ProgressObservationConfig) -> ProgressIngress {
            unimplemented!()
        }
        fn normalize_progress_event(&self, _: &serde_json::Value) -> Result<WorkerEvent, NormalizeError> {
            unimplemented!()
        }
        fn turn_boundary(&self, _: &WorkerEvent) -> Option<TurnEnd> {
            unimplemented!()
        }
        fn tool_use_interception_wiring(&self, _: &ToolUseInterceptionConfig) -> ToolUseInterceptionWiring {
            unimplemented!()
        }
        fn agent_rules_preamble(&self, _checkleft_pinned: bool) -> String {
            unimplemented!()
        }
        fn transcript_path_for_session(&self, _: &serde_json::Value) -> Option<String> {
            unimplemented!()
        }
        fn normalize_transcript_entry(&self, raw: serde_json::Value) -> serde_json::Value {
            let mut raw = raw;
            raw["marked"] = serde_json::Value::Bool(true);
            raw
        }
        fn extract_error_from_transcript(&self, _: &[serde_json::Value]) -> Option<String> {
            unimplemented!()
        }
        fn classify_error(&self, _: &str) -> WorkerErrorClass {
            unimplemented!()
        }
        fn structured_output_fallback(&self, _: StructuredOutputKind, _: &str) -> Vec<FallbackCandidate> {
            unimplemented!()
        }
    }

    #[test]
    fn normalize_lines_routes_through_the_driver() {
        // The regression this pins: the live-status loop must actually
        // call `AgentDriver::normalize_transcript_entry` on polled lines,
        // not just pass them through unchanged.
        let lines = vec![
            serde_json::json!({"tool_name": "Bash"}),
            serde_json::json!({"tool_name": "Read"}),
        ];
        let mut session = None;
        let out = normalize_lines(&MarkingDriver, &mut session, lines);
        assert_eq!(out.len(), 2);
        for line in &out {
            assert_eq!(line["marked"], serde_json::Value::Bool(true));
        }
    }

    #[test]
    fn codex_rollout_survives_normalize_redact_and_render_pipeline() {
        let lines = vec![
            serde_json::json!({
                "type":"event_msg",
                "payload":{"type":"agent_message","message":"inspecting the split module"}
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"inspecting the split module"}]}
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{
                    "type":"custom_tool_call",
                    "call_id":"call-1",
                    "name":"exec",
                    "input":"cargo test -p boss-engine"
                }
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{
                    "type":"custom_tool_call_output",
                    "call_id":"call-1",
                    "output":[{"type":"input_text","text":"all tests passed"}]
                }
            }),
            serde_json::json!({
                "type":"event_msg",
                "payload":{"type":"turn_aborted","reason":"interrupted"}
            }),
        ];
        let driver = boss_engine_driver::CodexDriver::default();
        let mut session = driver.transcript_session();
        let normalized = normalize_lines(&driver, &mut session, lines);
        let rendered = live_status::redact_and_assemble(&normalized);

        assert!(rendered.contains("inspecting the split module"), "{rendered}");
        assert!(rendered.contains("Bash(cargo test -p boss-engine)"), "{rendered}");
        assert!(rendered.contains("all tests passed"), "{rendered}");
        assert!(rendered.contains("turn aborted: interrupted"), "{rendered}");
    }

    #[test]
    fn codex_sensitive_command_and_correlated_output_are_both_dropped() {
        let lines = vec![
            serde_json::json!({
                "type":"response_item",
                "payload":{
                    "type":"custom_tool_call",
                    "call_id":"secret-call",
                    "name":"exec",
                    "input":"cat /Users/operator/.ssh/id_rsa"
                }
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{
                    "type":"custom_tool_call_output",
                    "call_id":"secret-call",
                    "output":"PRIVATE KEY BODY"
                }
            }),
        ];
        let driver = boss_engine_driver::CodexDriver::default();
        let mut session = driver.transcript_session();
        let normalized = normalize_lines(&driver, &mut session, lines);
        let rendered = live_status::redact_and_assemble(&normalized);

        assert!(rendered.is_empty(), "sensitive call/output leaked: {rendered}");
        assert_eq!(
            normalized[1]["tool_input"]["command"],
            "cat /Users/operator/.ssh/id_rsa"
        );
    }

    #[test]
    fn bedrock_streamed_chunks_replace_in_place_per_segment_in_live_status_buffer() {
        let driver = boss_engine_driver::OpencodeBedrockDriver::default();
        let mut session = driver.transcript_session();
        let mut buffer = Vec::new();
        let mut generation = 0;
        let update = |seq, update: Value| {
            serde_json::json!({
                "seq": seq,
                "ts_ms": 1000 + seq,
                "dir": "from_agent",
                "line": serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {"sessionId": "root", "update": update}
                })
                .to_string(),
            })
        };
        let chunk = |seq, kind: &str, text: &str| {
            update(
                seq,
                serde_json::json!({
                    "sessionUpdate": kind,
                    "messageId": "msg-1",
                    "content": {"type": "text", "text": text},
                }),
            )
        };
        let lines = vec![
            chunk(1, "agent_thought_chunk", "I should "),
            chunk(2, "agent_thought_chunk", "check the tests."),
            chunk(3, "agent_message_chunk", "Running "),
            chunk(4, "agent_message_chunk", "the focused test."),
            update(
                5,
                serde_json::json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": "call-1",
                    "title": "bash",
                    "status": "in_progress",
                    "rawInput": {"command": "bazel test //tools/boss/engine/live-status-runtime:live_status_runtime_test"},
                }),
            ),
            chunk(6, "agent_message_chunk", "All green."),
        ];

        ingest_transcript_generation(&driver, &mut session, &mut buffer, &mut generation, 1, lines);

        assert_eq!(buffer.len(), 4, "one entry per streamed segment: {buffer:#?}");
        assert_eq!(buffer[0]["content"][0]["type"], "thinking");
        assert_eq!(buffer[0]["content"][0]["thinking"], "I should check the tests.");
        assert_eq!(buffer[1]["content"][0]["type"], "text");
        assert_eq!(buffer[1]["content"][0]["text"], "Running the focused test.");
        assert_eq!(buffer[2]["content"][0]["type"], "tool_use");
        assert_eq!(buffer[2]["content"][0]["name"], "Bash");
        assert_eq!(buffer[3]["content"][0]["type"], "text");
        assert_eq!(buffer[3]["content"][0]["text"], "All green.");
        assert_ne!(
            buffer[1]["content"][0]["id"], buffer[3]["content"][0]["id"],
            "a tool call must start a new message segment"
        );
    }

    #[test]
    fn kiro_rendering_keeps_evidence_without_keyed_credentials() {
        let driver = boss_engine_driver::DriverRegistry::shared()
            .require_for_transcript("kiro")
            .unwrap();
        let path = "tools/boss/engine/driver/src/kiro/transcript.rs";
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let lines = vec![
            serde_json::json!({"payload":{"type":"assistant", "content":[{"type":"text", "text":format!("{path} {sha} AKIAIOSFODNN7EXAMPLE")}]}}),
            serde_json::json!({"payload":{"type":"tool_call", "toolName":"read_file", "toolCallId":"c", "args":{"path":path, "password":"hunter2", "refresh_token":"violet-rose-42"}}}),
            serde_json::json!({"payload":{"type":"session_metadata", "value":{"password":"hunter2", "refresh_token":"violet-rose-42"}}}),
        ];
        let normalized = normalize_lines(driver.as_ref(), &mut driver.transcript_session(), lines);
        let events = boss_transcript_markdown::parse_transcript_values(normalized);
        let rendered = boss_transcript_markdown::render_text(&events, &Default::default());
        assert!(rendered.contains(path), "{rendered}");
        assert!(rendered.contains(sha), "{rendered}");
        for secret in ["hunter2", "violet-rose-42", "AKIAIOSFODNN7EXAMPLE"] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }

    #[tokio::test]
    async fn kiro_sensitive_results_and_truncation_use_production_ingestion() {
        let driver = boss_engine_driver::DriverRegistry::shared()
            .require_for_transcript("kiro")
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("messages.jsonl");
        let call = serde_json::json!({"payload":{"type":"tool_call", "toolName":"read_file", "toolCallId":"c", "args":{"path":"/Users/x/.config/app/creds"}}});
        let result = serde_json::json!({"payload":{"type":"tool_result", "toolCallId":"c", "content":"violet-rose-42", "success":true}});
        std::fs::write(&path, format!("{call}\n{result}\n")).unwrap();
        let mut tail = TranscriptTail::new(path.clone());
        let mut session = driver.transcript_session();
        let mut buffer = Vec::new();
        let mut generation = 0;
        let lines = tail.poll().await.unwrap();
        ingest_transcript_generation(
            driver.as_ref(),
            &mut session,
            &mut buffer,
            &mut generation,
            tail.generation(),
            lines,
        );
        assert!(boss_engine_live_status_redact::should_drop_entry(&buffer[0]));
        assert!(live_status::redact_and_assemble(&buffer).is_empty());
        assert!(!serde_json::to_string(&buffer).unwrap().contains("violet-rose-42"));
        let events = boss_transcript_markdown::parse_transcript_values(buffer.clone());
        let rendered = boss_transcript_markdown::render_text(&events, &Default::default());
        assert!(!rendered.contains("violet-rose-42"), "{rendered}");

        // Leave a pending call in the old generation, then truncate to an
        // orphan result with the same id. Old correlation must not survive.
        let mut file = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        use std::io::Write;
        writeln!(file, "{call}").unwrap();
        let lines = tail.poll().await.unwrap();
        ingest_transcript_generation(
            driver.as_ref(),
            &mut session,
            &mut buffer,
            &mut generation,
            tail.generation(),
            lines,
        );
        std::fs::write(&path, format!("{result}\n")).unwrap();
        let lines = tail.poll().await.unwrap();
        ingest_transcript_generation(
            driver.as_ref(),
            &mut session,
            &mut buffer,
            &mut generation,
            tail.generation(),
            lines,
        );
        assert_eq!(buffer.len(), 1, "replayed rows must replace the old buffer");
        assert!(
            buffer[0].get("tool_name").is_none(),
            "stale call correlation survived truncation"
        );
        assert!(!serde_json::to_string(&buffer).unwrap().contains("violet-rose-42"));
        let events = boss_transcript_markdown::parse_transcript_values(buffer);
        let text = boss_transcript_markdown::render_text(&events, &Default::default());
        let markdown = boss_transcript_markdown::segments_to_markdown(&boss_transcript_markdown::events_to_segments(
            &events,
            &Default::default(),
        ));
        for rendered in [text, markdown] {
            assert!(!rendered.contains("violet-rose-42"), "{rendered}");
            assert!(rendered.contains("output withheld"), "{rendered}");
        }
    }

    #[derive(Default)]
    struct CountingBroadcaster {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LiveStatusBroadcaster for CountingBroadcaster {
        async fn broadcast_live_worker_states(&self) {
            self.calls.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct CannedResolver {
        path: TokioMutex<Option<PathBuf>>,
        containment: Option<PathBuf>,
    }

    impl CannedResolver {
        fn new(path: Option<PathBuf>) -> Self {
            Self {
                path: TokioMutex::new(path),
                containment: None,
            }
        }

        fn with_containment(path: PathBuf, containment: PathBuf) -> Self {
            Self {
                path: TokioMutex::new(Some(path)),
                containment: Some(containment),
            }
        }
    }

    #[async_trait]
    impl TranscriptPathResolver for CannedResolver {
        async fn transcript_path(&self, _run_id: &str) -> Option<PathBuf> {
            self.path.lock().await.clone()
        }

        async fn transcript_containment_root(&self, _run_id: &str) -> Option<PathBuf> {
            self.containment.clone()
        }
    }

    /// Driven by a test-owned current-thread runtime rather than
    /// `#[tokio::test]`, because [`codex_homes_override`] owns
    /// `CODEX_HOMES_ENV_TEST_LOCK` and must stay held for the whole run:
    /// this is not the only test in this binary that points the Codex
    /// homes root at a temp tree (see
    /// `spawn_flow::tests::codex_spawn_registers_live_worker_state_like_claude`),
    /// and libtest runs them on parallel threads. Holding the guard across
    /// an `.await` is what `clippy::await_holding_lock` names; `block_on`
    /// keeps it inside one blocking call on a runtime this test owns.
    #[test]
    fn codex_live_status_slot_uses_run_driver_and_redacted_rollout() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = tmp.path().join("homes");
        let run_id = "run-codex-live-status";
        let day = homes.join(run_id).join("sessions/2026/07/26");
        std::fs::create_dir_all(&day).unwrap();
        let transcript = day.join("rollout-2026-07-26T00-00-00-thread.jsonl");
        let lines = [
            serde_json::json!({
                "type":"event_msg",
                "payload":{"type":"agent_message","message":"inspecting codex rollout safely"}
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"inspecting codex rollout safely"}]}
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{
                    "type":"custom_tool_call",
                    "call_id":"secret-call",
                    "name":"exec",
                    "input":"cat /Users/operator/.ssh/id_rsa"
                }
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{
                    "type":"custom_tool_call_output",
                    "call_id":"secret-call",
                    "output":"PRIVATE KEY BODY"
                }
            }),
        ];
        let jsonl = lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&transcript, jsonl).unwrap();
        let _env = codex_homes_override(&homes);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(codex_live_status_slot_body(run_id, &transcript));
    }

    /// The async half of
    /// [`codex_live_status_slot_uses_run_driver_and_redacted_rollout`],
    /// split out so the homes-root guard can be held by the sync caller
    /// across the whole `block_on` without ever crossing an `.await`.
    async fn codex_live_status_slot_body(run_id: &str, transcript: &Path) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(crate::live_status::test_support::status_reply(
                    "reading the Codex rollout",
                )),
            )
            .expect(1)
            .mount(&server)
            .await;
        let utility: Arc<dyn UtilityModel> = Arc::new(
            boss_engine_utility_model::AnthropicUtilityModel::from_lookup(Some("test-key".to_owned()), |_| None)
                .with_endpoint(format!("{}/v1/messages", server.uri())),
        );
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(9, run_id, "gpt-5.6-terra", 0, None);
        let manager = LiveStatusManager::new();
        let broadcaster: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let resolver: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::new(Some(transcript.to_path_buf())));
        manager.start_slot(
            9,
            LiveStatusRun::new(run_id, Arc::new(boss_engine_driver::CodexDriver::default())),
            utility,
            registry.clone(),
            broadcaster,
            resolver,
        );
        manager.notify(9, Trigger::ActivityChanged(WorkerActivity::Working));

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if registry.get(9).and_then(|state| state.live_status).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Codex live-status slot did not summarize the rollout");

        let requests = server.received_requests().await.unwrap();
        let request = requests.first().expect("summarizer request");
        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("inspecting codex rollout safely"), "{body}");
        assert!(!body.contains("id_rsa"), "sensitive command leaked: {body}");
        assert!(!body.contains("PRIVATE KEY BODY"), "sensitive output leaked: {body}");
        assert_eq!(
            registry.get(9).unwrap().live_status.as_deref(),
            Some("reading the Codex rollout")
        );
        manager.stop_slot(9);
    }

    #[test]
    fn a_codex_spoke_custody_tail_summarizes_outside_the_driver_home() {
        let tmp = tempfile::tempdir().unwrap();
        let homes = tmp.path().join("homes");
        let custody = tmp.path().join("executions/exec-1/spoke/run-1");
        std::fs::create_dir_all(&custody).unwrap();
        let transcript = custody.join("transcript-gen.jsonl");
        let lines = [
            serde_json::json!({
                "type":"event_msg",
                "payload":{"type":"agent_message","message":"spoke custody transcript for Codex"}
            }),
            serde_json::json!({
                "type":"response_item",
                "payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"spoke custody transcript for Codex"}]}
            }),
        ];
        let jsonl = lines
            .iter()
            .map(serde_json::Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        std::fs::write(&transcript, jsonl).unwrap();
        let _env = codex_homes_override(&homes);

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(codex_spoke_custody_tail_body(&transcript, &custody));
    }

    async fn codex_spoke_custody_tail_body(transcript: &Path, custody: &Path) {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(crate::live_status::test_support::status_reply("reading the spoke copy")),
            )
            .expect(1)
            .mount(&server)
            .await;
        let utility: Arc<dyn UtilityModel> = Arc::new(
            boss_engine_utility_model::AnthropicUtilityModel::from_lookup(Some("test-key".to_owned()), |_| None)
                .with_endpoint(format!("{}/v1/messages", server.uri())),
        );
        let run_id = "run-codex-spoke-custody";
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(4, run_id, "gpt-5.6-terra", 0, None);
        let manager = LiveStatusManager::new();
        let broadcaster: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let resolver: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::with_containment(
            transcript.to_path_buf(),
            custody.to_path_buf(),
        ));
        manager.start_slot(
            4,
            LiveStatusRun::new(run_id, Arc::new(boss_engine_driver::CodexDriver::default())),
            utility,
            registry.clone(),
            broadcaster,
            resolver,
        );
        manager.notify(4, Trigger::ActivityChanged(WorkerActivity::Working));

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if registry.get(4).and_then(|state| state.live_status).is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Codex spoke slot did not summarize the custody transcript");

        let requests = server.received_requests().await.unwrap();
        let body = String::from_utf8_lossy(&requests.first().expect("summarizer request").body);
        assert!(body.contains("spoke custody transcript for Codex"), "{body}");
        assert_eq!(
            registry.get(4).unwrap().live_status.as_deref(),
            Some("reading the spoke copy")
        );
        manager.stop_slot(4);
    }

    /// Run one summarizer attempt against `reply` with a prior label already
    /// on the slot, and return the registry plus the debug snapshot once the
    /// attempt's outcome has been recorded.
    async fn run_attempt_with_prior_status(
        reply: serde_json::Value,
    ) -> (Option<String>, Option<String>, SlotDebugSnapshot) {
        let tmp = tempfile::tempdir().unwrap();
        let transcript = tmp.path().join("t.jsonl");
        let line = serde_json::json!({"type":"user","message":{"role":"user","content":"keep going on the refactor"}});
        std::fs::write(&transcript, format!("{line}\n")).unwrap();
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/messages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reply))
            .mount(&server)
            .await;
        let utility: Arc<dyn UtilityModel> = Arc::new(
            boss_engine_utility_model::AnthropicUtilityModel::from_lookup(Some("test-key".to_owned()), |_| None)
                .with_endpoint(format!("{}/v1/messages", server.uri())),
        );
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(9, "run-keep-prior", "claude-opus-4-7", 0, None);
        registry.set_live_status(9, Some("prior label".to_owned()));
        let prior_at = registry.get(9).unwrap().live_status_at;
        let manager = LiveStatusManager::new();
        let broadcaster: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let resolver: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::new(Some(transcript)));
        manager.start_slot(
            9,
            live_run("run-keep-prior"),
            utility,
            registry.clone(),
            broadcaster,
            resolver,
        );
        manager.notify(9, Trigger::ActivityChanged(WorkerActivity::Working));
        let debug_store = manager.debug_store();
        tokio::time::timeout(Duration::from_secs(5), async {
            while debug_store.snapshot_for(9).last_outcome_tag.is_none() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("summarizer outcome was never recorded");
        let snapshot = debug_store.snapshot_for(9);
        let state = registry.get(9).unwrap();
        assert_eq!(state.live_status_at, prior_at, "last_status_at must not advance");
        manager.stop_slot(9);
        (state.live_status, prior_at, snapshot)
    }

    #[tokio::test]
    async fn insufficient_input_reply_keeps_the_prior_status() {
        let (status, _, snapshot) = run_attempt_with_prior_status(
            crate::live_status::test_support::insufficient_input_reply("only a turn-start marker is present"),
        )
        .await;
        assert_eq!(status.as_deref(), Some("prior label"));
        assert_eq!(snapshot.last_outcome_tag.as_deref(), Some("insufficient_input"));
    }

    #[tokio::test]
    async fn free_text_reply_keeps_the_prior_status() {
        let (status, _, snapshot) = run_attempt_with_prior_status(serde_json::json!({
            "content": [{"type": "text", "text": "I cannot tell what the worker is doing."}],
            "stop_reason": "end_turn",
        }))
        .await;
        assert_eq!(status.as_deref(), Some("prior label"));
        assert_eq!(snapshot.last_outcome_tag.as_deref(), Some("malformed_reply"));
    }

    #[test]
    fn manager_start_replaces_existing_slot() {
        // start_slot on a slot that's already running tears down the
        // prior task before installing the new one. Otherwise a
        // re-spawn would leave the old loop alive and racing.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mgr = LiveStatusManager::new();
            let registry = Arc::new(LiveWorkerStateRegistry::new());
            registry.register_spawn(3, "run-a", "claude-opus-4-7", 0, None);
            let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
            let res: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::new(None));
            mgr.start_slot(
                3,
                live_run("run-a"),
                keyless_utility(),
                registry.clone(),
                bc.clone(),
                res.clone(),
            );
            assert!(mgr.has_slot(3));
            mgr.start_slot(3, live_run("run-b"), keyless_utility(), registry, bc, res);
            assert!(mgr.has_slot(3));
            mgr.stop_slot(3);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(!mgr.has_slot(3));
        });
    }

    /// Resolver whose liveness permit is scripted and whose probes are counted.
    struct ScriptedPermitResolver {
        permit: std::sync::Mutex<WorkerRefreshPermit>,
        probes: AtomicUsize,
    }

    impl ScriptedPermitResolver {
        fn new(permit: WorkerRefreshPermit) -> Self {
            Self {
                permit: std::sync::Mutex::new(permit),
                probes: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl TranscriptPathResolver for ScriptedPermitResolver {
        async fn transcript_path(&self, _run_id: &str) -> Option<PathBuf> {
            None
        }

        async fn worker_can_refresh(&self, _run_id: &str) -> WorkerRefreshPermit {
            self.probes.fetch_add(1, Ordering::Relaxed);
            *self.permit.lock().unwrap()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn skip_this_cycle_does_not_poll_liveness_at_the_floor() {
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(11, "run-11", "claude-opus-4-7", 0, None);
        registry.apply_event(
            11,
            &WorkerEvent::UserPromptSubmit {
                session_id: "s".into(),
                prompt: "go".into(),
            },
        );
        let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(ScriptedPermitResolver::new(WorkerRefreshPermit::SkipThisCycle));
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(11, live_run("run-11"), keyless_utility(), registry, bc, res_dyn);

        // Pass the Working deadline, then sit well beyond it.
        tokio::time::sleep(WORKING_TIMER_FLOOR + Duration::from_secs(1)).await;
        let at_deadline = res.probes.load(Ordering::Relaxed);
        tokio::time::sleep(Duration::from_secs(10)).await;
        let after = res.probes.load(Ordering::Relaxed);
        assert!(
            after - at_deadline <= 1,
            "a skipped cycle must not re-probe liveness every 50ms: {at_deadline} -> {after}"
        );
        mgr.stop_slot(11);
    }

    #[tokio::test(start_paused = true)]
    async fn loop_parked_on_stop_resumes_after_external_revival() {
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(12, "run-12", "claude-opus-4-7", 0, None);
        registry.apply_event(
            12,
            &WorkerEvent::UserPromptSubmit {
                session_id: "s".into(),
                prompt: "go".into(),
            },
        );
        let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(ScriptedPermitResolver::new(WorkerRefreshPermit::Stop));
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(12, live_run("run-12"), keyless_utility(), registry, bc, res_dyn);
        // The seeded activity wake parks the loop on the Stop permit.
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(res.probes.load(Ordering::Relaxed) >= 1);

        // Another path revived the worker (registry already Working); the
        // loop is told nothing except an ordinary tool event.
        *res.permit.lock().unwrap() = WorkerRefreshPermit::Refresh;
        mgr.notify(12, Trigger::PostToolUse);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let before_timer = res.probes.load(Ordering::Relaxed);

        // Timer-driven refresh must resume instead of parking for an hour.
        tokio::time::sleep(WORKING_TIMER_FLOOR + Duration::from_secs(1)).await;
        assert!(
            res.probes.load(Ordering::Relaxed) > before_timer,
            "the Working timer floor must fire again after external revival"
        );
        mgr.stop_slot(12);
    }

    #[tokio::test]
    async fn errored_transition_writes_literal_without_model_call() {
        // Errored → "errored — check logs" written directly. The
        // resolver has no transcript path, so any path that called
        // the model would block — this test passes only if the
        // literal short-circuit fires first.
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(1, "run-1", "claude-opus-4-7", 0, None);
        let bc = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(CannedResolver::new(None));
        let bc_dyn: Arc<dyn LiveStatusBroadcaster> = bc.clone();
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(
            1,
            live_run("run-1"),
            keyless_utility(),
            registry.clone(),
            bc_dyn,
            res_dyn,
        );
        mgr.notify(1, Trigger::ActivityChanged(WorkerActivity::Errored));
        // Let the task pick up the trigger and write the literal.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let state = registry.get(1).unwrap();
        assert_eq!(state.live_status.as_deref(), Some(live_status::ERRORED_LITERAL),);
        assert!(bc.calls.load(Ordering::Relaxed) >= 1);
        mgr.stop_slot(1);
    }

    #[tokio::test]
    async fn waiting_for_input_writes_literal_only_when_no_prior() {
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(2, "run-2", "claude-opus-4-7", 0, None);
        let bc = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(CannedResolver::new(None));
        let bc_dyn: Arc<dyn LiveStatusBroadcaster> = bc.clone();
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(
            2,
            live_run("run-2"),
            keyless_utility(),
            registry.clone(),
            bc_dyn,
            res_dyn,
        );
        // No prior status → literal lands.
        mgr.notify(2, Trigger::ActivityChanged(WorkerActivity::WaitingForInput));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            registry.get(2).unwrap().live_status.as_deref(),
            Some(live_status::AWAITING_INPUT_LITERAL),
        );

        // Now stamp a prior sentence and re-fire — the literal must
        // not overwrite it.
        registry.set_live_status(2, Some("investigating the bug".into()));
        mgr.notify(2, Trigger::ActivityChanged(WorkerActivity::WaitingForInput));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            registry.get(2).unwrap().live_status.as_deref(),
            Some("investigating the bug"),
        );
        mgr.stop_slot(2);
    }

    #[tokio::test]
    async fn activity_transitions_replace_state_literals_and_preserve_summaries() {
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(2, "run-2", "claude-opus-4-7", 0, None);
        mgr.start_slot(
            2,
            live_run("run-2"),
            keyless_utility(),
            registry.clone(),
            Arc::new(CountingBroadcaster::default()),
            Arc::new(CannedResolver::new(None)),
        );
        for (activity, prior, expected) in [
            (
                WorkerActivity::WaitingOnWork,
                live_status::AWAITING_INPUT_LITERAL,
                Some(live_status::WAITING_ON_WORK_LITERAL),
            ),
            (
                WorkerActivity::WaitOverdue,
                live_status::WAITING_ON_WORK_LITERAL,
                Some(live_status::WAIT_OVERDUE_LITERAL),
            ),
            (
                WorkerActivity::WaitingForInput,
                live_status::WAITING_ON_WORK_LITERAL,
                Some(live_status::AWAITING_INPUT_LITERAL),
            ),
            (
                WorkerActivity::WaitingForInput,
                live_status::WAIT_OVERDUE_LITERAL,
                Some(live_status::AWAITING_INPUT_LITERAL),
            ),
            (
                WorkerActivity::WaitingOnWork,
                "investigating the bug",
                Some("investigating the bug"),
            ),
            (
                WorkerActivity::WaitOverdue,
                "investigating the bug",
                Some("investigating the bug"),
            ),
            (WorkerActivity::Working, live_status::WAIT_OVERDUE_LITERAL, None),
            (WorkerActivity::Idle, live_status::AWAITING_INPUT_LITERAL, None),
        ] {
            registry.set_live_status(2, Some(prior.into()));
            mgr.notify(2, Trigger::ActivityChanged(activity));
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                registry.get(2).unwrap().live_status.as_deref(),
                expected,
                "{activity:?}"
            );
        }
        mgr.stop_slot(2);
    }

    #[tokio::test]
    async fn skip_this_cycle_does_not_write_waiting_on_work_or_wait_overdue_literals() {
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(13, "run-13", "claude-opus-4-7", 0, None);
        let prior = registry.get(13).unwrap();
        let prior_status = prior.live_status.clone();
        let prior_at = prior.live_status_at.clone();
        let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(ScriptedPermitResolver::new(WorkerRefreshPermit::SkipThisCycle));
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(13, live_run("run-13"), keyless_utility(), registry.clone(), bc, res_dyn);

        mgr.notify(13, Trigger::ActivityChanged(WorkerActivity::WaitingOnWork));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let skipped_work = registry.get(13).unwrap();
        assert_eq!(skipped_work.live_status, prior_status);
        assert_eq!(skipped_work.live_status_at, prior_at);
        assert!(skipped_work.live_status.is_none());
        assert!(skipped_work.live_status_at.is_none());

        mgr.notify(13, Trigger::ActivityChanged(WorkerActivity::WaitOverdue));
        tokio::time::sleep(Duration::from_millis(50)).await;
        let skipped_overdue = registry.get(13).unwrap();
        assert_eq!(skipped_overdue.live_status, prior_status);
        assert_eq!(skipped_overdue.live_status_at, prior_at);

        *res.permit.lock().unwrap() = WorkerRefreshPermit::Refresh;
        mgr.notify(13, Trigger::ActivityChanged(WorkerActivity::WaitOverdue));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            registry.get(13).unwrap().live_status.as_deref(),
            Some(live_status::WAIT_OVERDUE_LITERAL),
        );

        mgr.notify(13, Trigger::ActivityChanged(WorkerActivity::WaitingOnWork));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            registry.get(13).unwrap().live_status.as_deref(),
            Some(live_status::WAITING_ON_WORK_LITERAL),
        );
        mgr.stop_slot(13);
    }

    #[tokio::test]
    async fn shutdown_trigger_terminates_loop_quickly() {
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(4, "run-4", "claude-opus-4-7", 0, None);
        let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let res: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::new(None));
        mgr.start_slot(4, live_run("run-4"), keyless_utility(), registry, bc, res);
        assert!(mgr.has_slot(4));
        mgr.stop_slot(4);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!mgr.has_slot(4));
    }

    #[test]
    fn timer_delay_working_uses_floor_until_cooldown_satisfied() {
        // Anchor `now` ahead of the process start Instant so subtracting
        // the 10s age does not depend on host uptime.
        let now = Instant::now() + Duration::from_secs(60);
        // First Working tick with no prior success: full timer floor.
        let d = compute_timer_delay(WorkerActivity::Working, None, None, now);
        assert_eq!(d, WORKING_TIMER_FLOOR);
        // Just after a successful set: timer ticks down by the pinned age.
        let recent = now - Duration::from_secs(10);
        let d = compute_timer_delay(WorkerActivity::Working, Some(recent), None, now);
        assert_eq!(d, Duration::from_secs(50));
    }

    #[test]
    fn timer_delay_idle_clamps_to_grace_remaining() {
        let now = Instant::now() + Duration::from_secs(60);
        let recent = now - Duration::from_secs(5);
        let d = compute_timer_delay(WorkerActivity::Idle, None, Some(recent), now);
        assert_eq!(d, Duration::from_secs(25));
    }

    #[test]
    fn timer_delay_parks_in_quiet_states() {
        // Spawning / Terminated / Errored / WaitingForInput all park
        // the loop on the channel.
        let now = Instant::now();
        for activity in [
            WorkerActivity::Spawning,
            WorkerActivity::Terminated,
            WorkerActivity::Errored,
            WorkerActivity::WaitingForInput,
        ] {
            let d = compute_timer_delay(activity, None, None, now);
            assert_eq!(d, Duration::from_secs(3_600), "{activity:?}");
        }
    }

    #[tokio::test]
    async fn disabled_slot_clears_prior_status_and_skips_model_call() {
        // Toggle the slot off; the loop should clear any prior
        // status, broadcast the change, and (since there's no
        // transcript path) not even attempt a model call. With
        // the slot disabled, repeated triggers must not lead to
        // a non-None status reappearing.
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(6, "run-6", "claude-opus-4-7", 0, None);
        registry.set_live_status(6, Some("doing a thing".into()));
        let bc = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(CannedResolver::new(None));
        let bc_dyn: Arc<dyn LiveStatusBroadcaster> = bc.clone();
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(
            6,
            live_run("run-6"),
            keyless_utility(),
            registry.clone(),
            bc_dyn,
            res_dyn,
        );
        // Mark Working so the disable arm is the only barrier.
        mgr.notify(6, Trigger::ActivityChanged(WorkerActivity::Working));
        mgr.set_enabled(6, false);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(registry.get(6).unwrap().live_status.is_none());
        // Subsequent triggers stay quiet.
        mgr.notify(6, Trigger::Stop);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(registry.get(6).unwrap().live_status.is_none());
        mgr.stop_slot(6);
    }

    #[test]
    fn disabled_snapshot_returns_sorted_slot_ids() {
        let mgr = LiveStatusManager::new();
        mgr.set_initial_disabled_slots([3, 1, 7]);
        assert_eq!(mgr.disabled_snapshot(), vec![1, 3, 7]);
    }

    #[test]
    fn set_initial_disabled_slots_replaces_prior_set() {
        let mgr = LiveStatusManager::new();
        mgr.set_initial_disabled_slots([1, 2, 3]);
        mgr.set_initial_disabled_slots([5]);
        assert_eq!(mgr.disabled_snapshot(), vec![5]);
    }

    #[test]
    fn notify_returns_false_for_unknown_slot() {
        // Hook events that arrive before `start_slot` (or after
        // `stop_slot`) used to be silently dropped — one of the
        // suspected silent-failure modes the chore exists to surface.
        // The current implementation logs a `warn` on the drop; we
        // still assert the return value so a future refactor can't
        // accidentally swallow the false without us noticing.
        let mgr = LiveStatusManager::new();
        let delivered = mgr.notify(99, Trigger::Stop);
        assert!(!delivered, "notify on a slot with no task must return false");
    }

    #[tokio::test]
    async fn debug_store_records_last_trigger_kind() {
        // The `bossctl live-status debug` verb reads
        // `LiveStatusManager::debug_store()`. Confirm that a notify
        // round-trips into the per-slot snapshot — without this, the
        // verb would always report "no trigger received yet" even on
        // an actively-running worker.
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(7, "run-7", "claude-opus-4-7", 0, None);
        let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
        let res: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::new(None));
        mgr.start_slot(7, live_run("run-7"), keyless_utility(), registry, bc, res);
        mgr.notify(7, Trigger::Stop);
        tokio::time::sleep(Duration::from_millis(40)).await;
        let snap = mgr.debug_store().snapshot_for(7);
        assert_eq!(snap.last_trigger_kind.as_deref(), Some("stop"));
        assert!(snap.last_trigger_at_epoch_s.is_some());
        mgr.stop_slot(7);
    }

    #[test]
    fn stop_slot_forgets_debug_snapshot() {
        // The snapshot for a released slot must not leak into a
        // subsequent re-spawn.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mgr = LiveStatusManager::new();
            let registry = Arc::new(LiveWorkerStateRegistry::new());
            registry.register_spawn(8, "run-8", "claude-opus-4-7", 0, None);
            let bc: Arc<dyn LiveStatusBroadcaster> = Arc::new(CountingBroadcaster::default());
            let res: Arc<dyn TranscriptPathResolver> = Arc::new(CannedResolver::new(None));
            mgr.start_slot(8, live_run("run-8"), keyless_utility(), registry, bc, res);
            mgr.notify(8, Trigger::Stop);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(mgr.debug_store().snapshot_for(8).last_trigger_kind.is_some());
            mgr.stop_slot(8);
            // After stop_slot the snapshot is wiped.
            let snap = mgr.debug_store().snapshot_for(8);
            assert!(snap.last_trigger_kind.is_none());
        });
    }

    #[tokio::test]
    async fn budget_smoke_post_tool_use_only_every_k_triggers_summarize() {
        // Acceptance hook from chore 5: at the rate limit, K-1 of
        // every K PostToolUse triggers must be coalesced. We can't
        // exercise the model end-to-end in unit tests without a wire
        // mock, but we can prove the post-tool-use counter is the
        // only thing fronting the model call by checking that K-1
        // notifies do not advance the broadcast count past the
        // ActivityChanged → WaitingForInput literal that started it.
        let mgr = LiveStatusManager::new();
        let registry = Arc::new(LiveWorkerStateRegistry::new());
        registry.register_spawn(5, "run-5", "claude-opus-4-7", 0, None);
        let bc = Arc::new(CountingBroadcaster::default());
        let res = Arc::new(CannedResolver::new(None));
        let bc_dyn: Arc<dyn LiveStatusBroadcaster> = bc.clone();
        let res_dyn: Arc<dyn TranscriptPathResolver> = res.clone();
        mgr.start_slot(5, live_run("run-5"), keyless_utility(), registry, bc_dyn, res_dyn);
        // Drive the slot into Working so the post-tool-use trigger
        // doesn't hit the quiet-state guard.
        mgr.notify(5, Trigger::ActivityChanged(WorkerActivity::Working));
        for _ in 0..(POST_TOOL_USE_K - 1) {
            mgr.notify(5, Trigger::PostToolUse);
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
        // K-1 sub-modulo notifies all coalesce — no broadcast.
        assert_eq!(bc.calls.load(Ordering::Relaxed), 0);
        mgr.stop_slot(5);
    }

    /// Acceptance test: an increment via the legacy `inc_*`
    /// wrapper and a direct increment via the framework handle both
    /// show up in `snapshot()` and in `registry.counter_value()`.
    #[test]
    fn dispatcher_stats_dual_surface_consistency() {
        let registry = Arc::new(Registry::new());
        register_metrics(&registry);
        let stats = DispatcherStats::new(registry.clone());

        // Increment via the legacy shim.
        stats.inc_hook_events_total();

        let snap = stats.snapshot();
        assert_eq!(snap.hook_events_total, 1, "snapshot must reflect inc_* increment");
        assert_eq!(
            registry.counter_value(DISPATCHER_HOOK_EVENTS_TOTAL.name()),
            Some(1),
            "registry.counter_value must reflect inc_* increment"
        );

        // Increment via the framework handle directly.
        DISPATCHER_HOOK_EVENTS_TOTAL.inc(&registry);

        let snap2 = stats.snapshot();
        assert_eq!(
            snap2.hook_events_total, 2,
            "snapshot must reflect direct handle increment"
        );
        assert_eq!(
            registry.counter_value(DISPATCHER_HOOK_EVENTS_TOTAL.name()),
            Some(2),
            "registry.counter_value must reflect direct handle increment"
        );

        // Spot-check a second counter via both surfaces.
        stats.inc_persist_updated();
        stats.inc_persist_updated();
        let snap3 = stats.snapshot();
        assert_eq!(snap3.transcript_path_persist_updated, 2);
        assert_eq!(
            registry.counter_value(DISPATCHER_TRANSCRIPT_PATH_PERSIST_UPDATED.name()),
            Some(2),
        );
    }
}
