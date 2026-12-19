//! Background-coordinator trust roots, completion staging caches, queued-dispatch
//! refresh machinery, and id counters.
//!
//! Held as one field on [`super::ServerState`] so features in these areas edit
//! this file instead of growing the shared server-state struct.

use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicBool, AtomicU64};

use super::bg_coordinator::BackgroundSlot;
use super::ci_jobs::BgCiRetryLocks;
use super::republish_coalescer::RepublishCoalescer;

/// Background-coordinator, staging-cache, queued-dispatch, and counter state
/// previously inlined on [`super::ServerState`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct BackgroundState {
    /// Per-PR/job locks for background coordinator CI retries. Serializes
    /// reserve-then-retry of the same job without blocking other jobs.
    #[builder(default)]
    pub(super) bg_ci_retry_locks: BgCiRetryLocks,
    /// Engine-owned background session trust root; never supplied by an RPC.
    #[builder(default)]
    pub(super) bg_coordinator_pid: StdMutex<Option<libc::pid_t>>,
    /// The single turn selected by the engine, never by RPC input.
    #[builder(default)]
    pub(super) bg_coordinator_event: StdMutex<Option<boss_work_db::gatekeeper_guard::GatekeeperBinding>>,
    #[builder(default)]
    pub(super) bg_coordinator: StdMutex<BackgroundSlot>,
    /// Primary-path `execution_id → pr_url` staging cache. Populated
    /// by `dispatch_live_worker_state` from `PostToolUse` Bash
    /// hooks that surface a `gh pr create` (or `view` / `edit`)
    /// URL in `tool_response.stdout`. Read by
    /// `WorkerCompletionHandler::on_stop` (and `recheck_for_pr`)
    /// on the matching Stop to skip the `jj log` + `gh api` PR
    /// reconstruction entirely.
    ///
    /// Shared with the completion handler via
    /// `WorkerCompletionHandler::with_staged_pr_urls` so writes
    /// here and reads in `on_stop` see the same map.
    #[builder(default = Arc::new(boss_engine_completion::pr_url_capture::StagedPrUrlCache::new()))]
    pub(super) staged_pr_urls: Arc<boss_engine_completion::pr_url_capture::StagedPrUrlCache>,
    /// In-memory set of `revision_implementation` execution IDs that ran a
    /// `jj git push` command since their last Stop boundary. Shared with the
    /// completion handler so `on_stop_inner`'s SHA-delta gate can confirm
    /// the revision was the one that moved the PR head.
    #[builder(default = Arc::new(boss_engine_completion::pr_url_capture::StagedRevisionPushCache::new()))]
    pub(super) staged_revision_pushes: Arc<boss_engine_completion::pr_url_capture::StagedRevisionPushCache>,
    /// In-memory `execution_id → error` staging map for `boss propose`
    /// submissions that failed. Populated by the `PostToolUse` hook
    /// dispatcher; consumed by the completion handler's
    /// `proposal_channel_error` pass, which files an attention and
    /// increments `worker_proposals.channel_error`. See
    /// [`boss_engine_completion::proposal_channel_error`].
    #[builder(default = Arc::new(boss_engine_completion::proposal_channel_error::ProposalChannelErrorTracker::new()))]
    pub(super) staged_proposal_channel_errors:
        Arc<boss_engine_completion::proposal_channel_error::ProposalChannelErrorTracker>,
    /// In-memory `execution_id → abandoned commands` staging map for Codex
    /// `command_execution` items whose `item.started` was observed with no
    /// matching `item.completed` before the turn boundary. Populated by the
    /// worker-event dispatcher from a `WorkerEvent::Notification` carrying
    /// [`boss_engine_driver::codex::UNOBSERVED_COMMAND_MARKER`]; shared with the
    /// completion handler so `on_stop`'s unobserved-command pass and its
    /// `no-changes-needed` refusal gate see the same state. See
    /// [`boss_engine_completion::codex_unobserved_command`].
    #[builder(default = Arc::new(boss_engine_completion::codex_unobserved_command::UnobservedCommandTracker::new()))]
    pub(super) staged_unobserved_commands:
        Arc<boss_engine_completion::codex_unobserved_command::UnobservedCommandTracker>,
    /// Held across a whole recompute-and-store of the queued order, so a
    /// computation that read the queue earlier can never store after one that
    /// read it later.
    #[builder(default)]
    pub(super) queued_dispatch_refresh: StdMutex<()>,
    /// Single-flight state (IDLE / RUNNING / DIRTY) coalescing
    /// fire-and-forget queued-dispatch invalidation bursts onto at most one
    /// active refresh pass plus one trailing pass.
    #[builder(default)]
    pub(super) queued_dispatch_coalesce_state: RepublishCoalescer,
    #[builder(default)]
    pub(super) live_worker_broadcast: super::live_worker_broadcast::LiveWorkerBroadcast,
    /// Set while a retry of the queued-order refresh is scheduled behind an
    /// outstanding dispatch claim, so a burst of invalidations arms one.
    #[builder(default)]
    pub(super) queued_dispatch_retry_pending: AtomicBool,
    /// Epoch second of the pending timer that re-evaluates the queued order
    /// when a backed-off row's `dispatch_not_before` passes.
    #[builder(default)]
    pub(super) queued_dispatch_wakeup_at: StdMutex<Option<i64>>,
    /// Late-bound hook that re-publishes the queued order on a spawned task,
    /// for mutation paths that hold only a `&ServerState`.
    #[builder(default)]
    pub(super) queued_dispatch_changed: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>>,
    /// Source of `session-<boot_id>-<n>` ids; see [`super::ServerState::boot_id`].
    /// A fresh engine always starts at 1.
    #[builder(default = AtomicU64::new(1))]
    pub(super) next_session_id: AtomicU64,
    /// Mint tokens for `ServerState::delivery_waiters` entries so
    /// `take_delivery_waiter` can remove exactly the waiter a given
    /// `inject_pane_text_verified` call registered, even when other
    /// waiters for the same run are concurrently outstanding.
    #[builder(default)]
    pub(super) next_delivery_token: AtomicU64,
    /// Monotonic counter stamped at entry to each `dispatch_staged_worker_event_fanout`
    /// pass so post-interrupt probe writes can distinguish an earlier turn's
    /// still-draining `Stop` fan-out from the boundary produced after the write.
    #[builder(default)]
    pub(super) next_fanout_seq: AtomicU64,
    /// Monotonic counter used to mint probe ids (`probe-{n}`). Probe
    /// ids only need to be unique for the lifetime of one engine
    /// process — they correlate a `ProbeRun` request with its
    /// follow-up `ProbeReplied` push, and clients don't persist them.
    #[builder(default = AtomicU64::new(1))]
    pub(super) next_probe_id: AtomicU64,
    /// Runs with a spawned wait-resume delivery task currently in flight,
    /// so shared liveness sweeps deduplicate async delivery per run without
    /// awaiting transport completion.
    #[builder(default)]
    pub(super) wait_resume_dispatching: StdMutex<std::collections::HashSet<String>>,
}

impl BackgroundState {
    /// Fresh state for a starting engine: empty staging caches, idle
    /// queued-dispatch machinery, and id counters at their first value.
    pub(super) fn new() -> Self {
        Self::builder().build()
    }
}

impl Default for BackgroundState {
    fn default() -> Self {
        Self::new()
    }
}
