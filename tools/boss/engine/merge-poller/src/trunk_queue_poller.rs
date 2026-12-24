//! Trunk merge-queue state ingestion — the [`TrunkQueueProbe`] sibling of
//! [`crate::CommandMergeProbe`].
//!
//! Deliberately *not* a free-running loop of its own: [`TrunkQueueProbe`]
//! is a plain state machine driven from the merge poller's own wait loop
//! (`merge_poller::spawn_loop`), so it inherits that sweep's publisher
//! plumbing, error accounting, and lifetime. See
//! `tools/boss/docs/designs/trunk-merge-queue-integration-queue-backed-
//! merges-merging-ui.md` §"Queue state ingestion: polling".
//!
//! # What one pass does
//!
//! 1. Read every `active` `trunk_merge_intents` row (a cheap local-DB
//!    read; no Trunk traffic) and group it by `(repo, target_branch)`.
//!    That set is not merge-verb-only: an episode a human started through
//!    Trunk's own affordance is adopted into it by
//!    [`crate::trunk_queue_adopt`] the moment the merge poller sees Trunk's
//!    head check report an eviction — otherwise this pass would enumerate
//!    only the episodes Boss itself submitted and every other one would go
//!    unremediated. Adopted rows are ordinary members here and take every
//!    path below unchanged.
//! 2. For each group whose cadence tier has elapsed, issue **one**
//!    `getQueue` call — it returns queue state plus every enqueued PR, so
//!    position and per-PR state for every tracked entry arrive together.
//! 3. Each tracked PR still in `enqueuedPullRequests` gets its Merging-UI
//!    columns rewritten; each one that has *left* costs one
//!    `getSubmittedPullRequest` to resolve the terminal state it left for.
//!
//! # What it owns, and what it deliberately doesn't
//!
//! It owns `tasks.merge_queue_state` / `merge_queue_detail` for
//! `trunk_queue` products (the GitHub probe stands off them via
//! `PrPollStateInput::preserve_merge_queue_state`) and
//! `trunk_merge_intents.last_trunk_state`.
//!
//! It does **not** decide that a PR merged: Trunk's `merged` state only
//! retires the intent, because the GitHub-side probe already detects the
//! merged PR and runs the whole `mark_merged()` cascade (design §"The
//! merge verb"). And it does **not** remediate an eviction or a mid-queue
//! conflict — observing `failed`/`pending_failure` records the state and
//! leaves the intent `active` for the `ci_watch` eviction path to pick up;
//! observing (via `conflict_watch`) that the entry was superseded by a
//! conflict leaves the fix to the conflict resolver too. An eviction whose
//! cause is itself a merge conflict is the one it routes by hand: the
//! [`conflict_handoff`] submodule asks the conflict resolver for a revision
//! there and then, because GitHub often still calls such a PR mergeable and
//! the resolver would otherwise never hear of it. What it *does* own
//! on the write side is narrowly scoped to those two owners handing back
//! control: once `ci_watch::on_ci_resolved` or `conflict_watch::on_resolved`
//! marks an intent [`crate::trunk_merge::TRUNK_INTENT_AWAITING_RESUBMIT`]
//! (the fix landed), this module calls `submitPullRequest` again; once
//! `conflict_watch::on_conflict_detected` marks one
//! [`crate::trunk_merge::TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`] (a live entry
//! just went conflicting), this module calls `cancelPullRequest` — design
//! §"Eviction: a first-class failure signal" / §"Coordination with
//! conflict_watch / ci_watch".

use boss_engine_storage_values::merge_ledger::MergeLedgerEvent;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use boss_protocol::{CreateAttentionItemInput, FrontendEvent};
use boss_trunk_client::{
    GetQueueRequest, ListPullRequestsRequest, ListPullRequestsResponse, SubmitPullRequestRequest, TrunkError,
    TrunkPrLookup, TrunkPrRef, TrunkPrState, TrunkPullRequest, TrunkQueue, TrunkQueueState, TrunkRepoRef,
};

use crate::conflict_stop_gate::{self, ConflictClearance};
use crate::host::ConflictHandling;
use crate::metrics::Registry;
use crate::trunk_merge::{
    TRUNK_INTENT_AWAITING_RESUBMIT, TRUNK_INTENT_HELD_FOR_REVIEW, TRUNK_INTENT_SUBMIT_FAILED,
    TRUNK_INTENT_SUPERSEDED_BY_CONFLICT, TRUNK_INTENT_WITHDRAW, is_terminal_trunk_state,
    is_trunk_intent_held_for_review, trunk_repo_ref,
};
use crate::work::{ActiveTrunkMergeIntent, PendingMergeCheck, WorkDb};
use crate::{CommandMergeProbe, MergeProbe, PrLifecycleProbe, PrLifecycleState, RequiredCheckFailure};
use boss_execution_contracts::ExecutionPublisher;

// ── Metrics ───────────────────────────────────────────────────────────────

crate::register_counter!(
    QUEUE_PROBES,
    "trunk_queue_poller.queue_probes",
    "getQueue calls issued (one per (repo, target_branch) with >=1 active intent, per cadence tick)."
);
crate::register_counter!(
    QUEUE_PROBE_FAILURES,
    "trunk_queue_poller.queue_probe_failures",
    "getQueue calls that failed, putting the queue into exponential backoff."
);
crate::register_counter!(
    ENTRY_LOOKUPS,
    "trunk_queue_poller.entry_lookups",
    "getSubmittedPullRequest calls issued to resolve an entry that left the queue."
);
crate::register_counter!(
    STATE_WRITES,
    "trunk_queue_poller.state_writes",
    "Merging-UI column writes that actually changed a task's stored queue state."
);
crate::register_counter!(
    INTENTS_RETIRED,
    "trunk_queue_poller.intents_retired",
    "Active merge intents retired to a terminal status by the queue poller."
);
crate::register_counter!(
    ATTENTIONS_FILED,
    "trunk_queue_poller.attentions_filed",
    "Attention items filed for a paused/draining queue, an unreachable/rejecting API, or a cancelled entry."
);
crate::register_counter!(
    EVICTIONS_DETECTED,
    "trunk_queue_poller.evictions_detected",
    "Trunk queue evictions that flipped the parent to blocked: ci_failure via ci_watch::on_trunk_queue_eviction_detected."
);
crate::register_counter!(
    RESUBMITS,
    "trunk_queue_poller.resubmits",
    "submitPullRequest calls issued to auto-resubmit an eviction/conflict-superseded intent whose fix landed."
);
crate::register_counter!(
    QUEUE_CANCELLATIONS,
    "trunk_queue_poller.queue_cancellations",
    "cancelPullRequest calls issued to pull an intent out of the queue for a mid-queue conflict."
);

/// Register every counter this module declares. Called from
/// `metrics_init::init_all` at engine startup.
pub fn init(registry: &Registry) {
    registry.register_counter(&QUEUE_PROBES);
    registry.register_counter(&QUEUE_PROBE_FAILURES);
    registry.register_counter(&ENTRY_LOOKUPS);
    registry.register_counter(&STATE_WRITES);
    registry.register_counter(&INTENTS_RETIRED);
    registry.register_counter(&ATTENTIONS_FILED);
    registry.register_counter(&EVICTIONS_DETECTED);
    registry.register_counter(&RESUBMITS);
    registry.register_counter(&QUEUE_CANCELLATIONS);
}

/// Fold one pass's [`TrunkSweepOutcome`] into the registry.
pub fn record_pass_metrics(metrics: &Registry, outcome: &TrunkSweepOutcome) {
    QUEUE_PROBES.inc_by(metrics, outcome.queues_probed as u64);
    QUEUE_PROBE_FAILURES.inc_by(metrics, outcome.probe_failures as u64);
    ENTRY_LOOKUPS.inc_by(metrics, outcome.entry_lookups as u64);
    STATE_WRITES.inc_by(metrics, outcome.state_writes as u64);
    INTENTS_RETIRED.inc_by(metrics, outcome.intents_retired as u64);
    ATTENTIONS_FILED.inc_by(metrics, outcome.attentions_filed as u64);
    EVICTIONS_DETECTED.inc_by(metrics, outcome.evictions_detected as u64);
    RESUBMITS.inc_by(metrics, outcome.resubmits as u64);
    QUEUE_CANCELLATIONS.inc_by(metrics, outcome.queue_cancellations as u64);
}

// ── Tunables ──────────────────────────────────────────────────────────────

/// `tasks.merge_queue_state` value for any live Trunk entry. Shared with
/// the GitHub-native queue path on purpose: `isInMergingSection` in the
/// macOS app keys on the column being non-NULL, and `"queued"` is what it
/// already understands — the mechanism is disambiguated inside
/// `merge_queue_detail` by `source: "trunk"`.
pub const MERGE_QUEUE_STATE_QUEUED: &str = "queued";

/// How often the poller re-reads the (local, cheap) active-intent list
/// when no queue is currently tracked. "Idle off" in the design means *no
/// Trunk API traffic* while nothing is enqueued — not no wakeups: a merge
/// click has to be noticed somehow, and `handle_trunk_queue_merge`
/// deliberately does not kick the PR reconciler (that kick wakes the
/// GitHub probe, which has nothing to do for a `trunk_queue` product).
const IDLE_RESCAN_INTERVAL: Duration = Duration::from_secs(15);

/// First backoff step after a failed `getQueue`, doubling per consecutive
/// failure up to [`BACKOFF_CAP`]. Unjittered: `boss_trunk_client` already
/// jitters its own in-call retries, and a single-operator engine has no
/// thundering-herd to spread.
const BACKOFF_BASE: Duration = Duration::from_secs(30);
/// Ceiling on the per-queue backoff, so a long Trunk outage costs 12
/// requests/hour per queue rather than compounding to hours of silence.
const BACKOFF_CAP: Duration = Duration::from_secs(5 * 60);

/// Cadence of the `listPullRequests since=<last sweep>` reconciliation
/// backstop, independent of the 15 s/30 s point-probe cadence above.
/// Catches transitions the point probes (`getQueue` plus a per-missing-
/// entry `getSubmittedPullRequest`) missed — e.g. an entry that both
/// joined and left the queue between two `getQueue` calls. Ten minutes
/// matches the design's stated backstop cadence: frequent enough that a
/// missed transition doesn't strand a card indefinitely, infrequent
/// enough to add negligible Trunk API traffic on top of the point probes.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Hard cap on pages walked by one reconciliation call to
/// `listPullRequests`. At the default `take` of 50 this covers 1000 PRs
/// per queue per attempt — far more than one repo's branch should ever
/// have concluded inside one [`RECONCILE_INTERVAL`] window — while
/// bounding worst-case Trunk traffic and wall-clock for a single sweep.
const RECONCILE_MAX_PAGES: usize = 20;

/// How long a queue must be continuously unreachable, while entries are
/// being tracked, before the operator gets told. Short enough to catch a
/// real outage during a merge, long enough that a Trunk blip riding out
/// two or three backoff steps stays silent.
const UNREACHABLE_ATTENTION_AFTER: Duration = Duration::from_secs(15 * 60);

pub use boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_ENTRY_CANCELLED_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_NOT_RUNNING_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::TRUNK_QUEUE_UNREACHABLE_ATTENTION_KIND;
pub use boss_engine_storage_values::attention_kinds::TRUNK_TOKEN_REJECTED_ATTENTION_KIND;

/// How long an `active` intent may sit at a terminal `last_trunk_state`
/// (`failed`/`pending_failure`) with **no** in-flight CI remediation before
/// the operator is told.
///
/// This is a cause-agnostic backstop, not a fix for any one bug. The
/// stranding it exists to catch — a PR out of the Trunk queue, its card
/// still rendering "Merging", nobody informed — was produced once by a
/// circular auto-resubmit gate and once by a worker taking a terminal
/// no-push exit, and there is no reason to believe those are the last two
/// ways to reach it. Anything that leaves this shape for six hours is a
/// defect, whatever produced it.
///
/// Six hours is deliberately far longer than a healthy remediation cycle
/// (spawn a revision, push, wait for CI, resubmit — minutes to low hours,
/// and the whole of it keeps a `pending`/`running` `ci_remediations` row
/// alive, which suppresses this entirely), and far shorter than the 50 h 23 m
/// a real PR was stranded for before a human noticed.
const STALLED_RESUBMIT_ATTENTION_AFTER_SECS: i64 = 6 * 60 * 60;

// ── Transport seam ────────────────────────────────────────────────────────

/// The Trunk verbs this poller issues, behind a trait so tests can drive
/// the whole state machine without a mock HTTP server.
///
/// Deliberately narrower than [`boss_trunk_client::TrunkClient`]: the
/// poller issues only the entry-level writes the auto-resubmit /
/// conflict-during-queue coordination needs (`submitPullRequest`,
/// `cancelPullRequest`) — never queue-lifecycle administration (creating,
/// deleting, or pausing a queue, concurrency-mode changes,
/// `setImpactedTargets`). `restartTestsOnPullRequest` is also an
/// entry-level verb per the design's non-goals section, and is the
/// flake-retrigger action the brief calls for on a still-live entry, but it
/// is not wired up in this trait yet.
#[async_trait]
pub trait TrunkQueueApi: Send + Sync {
    async fn get_queue(&self, request: &GetQueueRequest) -> Result<TrunkQueue, TrunkError>;
    async fn get_submitted_pull_request(&self, request: &TrunkPrLookup) -> Result<TrunkPullRequest, TrunkError>;
    async fn list_pull_requests(
        &self,
        request: &ListPullRequestsRequest,
    ) -> Result<ListPullRequestsResponse, TrunkError>;
    async fn submit_pull_request(&self, request: &SubmitPullRequestRequest) -> Result<(), TrunkError>;
    async fn cancel_pull_request(&self, request: &TrunkPrLookup) -> Result<(), TrunkError>;
}

#[async_trait]
impl TrunkQueueApi for boss_trunk_client::TrunkClient {
    async fn get_queue(&self, request: &GetQueueRequest) -> Result<TrunkQueue, TrunkError> {
        boss_trunk_client::TrunkClient::get_queue(self, request).await
    }

    async fn get_submitted_pull_request(&self, request: &TrunkPrLookup) -> Result<TrunkPullRequest, TrunkError> {
        boss_trunk_client::TrunkClient::get_submitted_pull_request(self, request).await
    }

    async fn list_pull_requests(
        &self,
        request: &ListPullRequestsRequest,
    ) -> Result<ListPullRequestsResponse, TrunkError> {
        boss_trunk_client::TrunkClient::list_pull_requests(self, request).await
    }

    async fn submit_pull_request(&self, request: &SubmitPullRequestRequest) -> Result<(), TrunkError> {
        boss_trunk_client::TrunkClient::submit_pull_request(self, request).await
    }

    async fn cancel_pull_request(&self, request: &TrunkPrLookup) -> Result<(), TrunkError> {
        boss_trunk_client::TrunkClient::cancel_pull_request(self, request).await
    }
}

// ── Cadence ───────────────────────────────────────────────────────────────

/// Per-queue polling cadence, the Trunk analogue of
/// [`crate::PollTier`]. Chosen so the Merging lane is never
/// more than ~30 s stale while anything is enqueued, at 2-4 requests/min
/// against an API with no documented rate limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrunkPollTier {
    /// At least one tracked entry is testing, or has passed tests and is
    /// about to merge — the states that move fastest and that an operator
    /// is most likely watching. 15 s, matching the GitHub probe's Hot tier.
    Testing,
    /// Everything tracked is merely waiting its turn. Position churn is
    /// slower than test progress, so 30 s.
    Pending,
}

impl TrunkPollTier {
    pub fn interval(self) -> Duration {
        match self {
            TrunkPollTier::Testing => Duration::from_secs(15),
            TrunkPollTier::Pending => Duration::from_secs(30),
        }
    }
}

/// Whether an observed Trunk PR state puts its queue on the fast tier.
fn is_fast_tier_state(state: &TrunkPrState) -> bool {
    matches!(state, TrunkPrState::Testing | TrunkPrState::TestsPassed)
}

/// Whether a previous pass already resolved this intent's exit from the
/// queue into a terminal Trunk state. True only for an intent that stayed
/// `active` afterwards — i.e. an eviction, since `merged`/`cancelled`
/// retire the intent and so never reach a later pass.
fn already_resolved_terminal(member: &ActiveTrunkMergeIntent) -> bool {
    member
        .intent
        .last_trunk_state
        .as_deref()
        .is_some_and(|state| is_terminal_trunk_state(&TrunkPrState::from(state.to_owned())))
}

/// Whether `ci_watch::on_ci_resolved` or `conflict_watch::on_resolved` has
/// flipped this intent's sentinel to [`TRUNK_INTENT_AWAITING_RESUBMIT`] —
/// the fix landed and it's clear to call `submitPullRequest` again.
fn is_awaiting_resubmit(member: &ActiveTrunkMergeIntent) -> bool {
    member.intent.last_trunk_state.as_deref() == Some(TRUNK_INTENT_AWAITING_RESUBMIT)
}

/// Whether `conflict_watch::on_conflict_detected` has flipped this intent's
/// sentinel to [`TRUNK_INTENT_SUPERSEDED_BY_CONFLICT`] — a conflict was
/// detected while it was still live in the queue and it needs to be pulled
/// out via `cancelPullRequest`.
fn is_superseded_by_conflict(member: &ActiveTrunkMergeIntent) -> bool {
    member.intent.last_trunk_state.as_deref() == Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
}

/// Whether a Merge-click CI rebase whose rebased head is still red has
/// asked the poller to pull the PR out of Trunk and then retire the
/// intent. Distinct from [`is_superseded_by_conflict`]: that sentinel
/// waits for conflict resolution to resubmit; this one is a withdrawal.
fn is_withdrawing(member: &ActiveTrunkMergeIntent) -> bool {
    member.intent.last_trunk_state.as_deref() == Some(TRUNK_INTENT_WITHDRAW)
}

/// Whether a review fix holds the merge request this submission belongs to,
/// so it is out of the queue (or on its way out) until the hold is released.
fn is_held_for_review(member: &ActiveTrunkMergeIntent) -> bool {
    is_trunk_intent_held_for_review(member.intent.last_trunk_state.as_deref())
}

/// Whether a failed `submitPullRequest` left this intent in place because
/// the rollback delete also failed. Trunk never accepted the PR, so a
/// missing-entry probe would only 404.
fn is_submit_failed(member: &ActiveTrunkMergeIntent) -> bool {
    member.intent.last_trunk_state.as_deref() == Some(TRUNK_INTENT_SUBMIT_FAILED)
}

/// Whether the Merge click landed while the PR was still a draft the engine
/// has yet to publish, so it was never submitted.
fn is_awaiting_publication(member: &ActiveTrunkMergeIntent) -> bool {
    member.intent.last_trunk_state.as_deref() == Some(boss_work_db::TRUNK_INTENT_AWAITING_PUBLICATION)
}

/// Task statuses past which a merge intent is moot — the card has left the
/// review lifecycle entirely, so there is nothing left to render or
/// resubmit. Their intents are retired instead of polled forever (a PR
/// merged outside the queue would otherwise 404 from
/// `getSubmittedPullRequest` on every sweep, indefinitely).
fn is_terminal_task_status(status: &str) -> bool {
    matches!(status, "done" | "archived")
}

/// A finished or archived card's request was ended, but its Trunk submission
/// is still live: it has to be cancelled remotely, not just forgotten locally.
fn still_owes_withdrawal(ctx: &TrunkSweepContext<'_>, member: &ActiveTrunkMergeIntent) -> bool {
    if !is_terminal_task_status(&member.task_status) {
        return false;
    }
    member.intent.last_trunk_state.as_deref() == Some(TRUNK_INTENT_HELD_FOR_REVIEW)
        || (is_withdrawing(member) && ctx.work_db.merge_request_end_withdraws_submission().unwrap_or(true))
}

/// Re-read `member`'s intent: the pass's snapshot is stale after any await,
/// and the request may have ended, a review fix may have held it, or the
/// intent been retired meanwhile. An unreadable row counts as ended, so the
/// next pass decides instead.
fn ended_since_snapshot(ctx: &TrunkSweepContext<'_>, member: &ActiveTrunkMergeIntent) -> bool {
    match ctx.work_db.get_active_trunk_merge_intent(&member.intent.work_item_id) {
        Ok(Some(current)) => {
            current.id != member.intent.id
                || current.last_trunk_state.as_deref() == Some(TRUNK_INTENT_WITHDRAW)
                || is_trunk_intent_held_for_review(current.last_trunk_state.as_deref())
        }
        Ok(None) => true,
        Err(err) => {
            tracing::warn!(
                intent_id = %member.intent.id,
                work_item_id = %member.intent.work_item_id,
                ?err,
                "trunk queue poller: failed to re-read merge intent; leaving it for the next cycle",
            );
            true
        }
    }
}

/// Whether someone can see `member`'s card on the board.
fn is_visible_card(member: &ActiveTrunkMergeIntent) -> bool {
    !member.task_deleted && member.task_status != "archived"
}

/// Whether `member` is a merge actually waiting on its queue, as opposed to an
/// ended request that only still has to be cancelled.
fn is_waiting_member(member: &ActiveTrunkMergeIntent) -> bool {
    is_visible_card(member)
        && !is_terminal_task_status(&member.task_status)
        && !is_withdrawing(member)
        && !is_held_for_review(member)
}

/// The sentence a queue-level attention adds when cancels are stuck behind the
/// same queue, so they are not hidden by the waiting count.
fn owed_withdrawals_note(members: &[ActiveTrunkMergeIntent]) -> String {
    match members.iter().filter(|member| is_withdrawing(member)).count() {
        0 => String::new(),
        owed => format!("\n\n{owed} ended merge request(s) still have to be cancelled in this queue."),
    }
}

/// Backoff before the next `getQueue` after `consecutive_failures`
/// consecutive failures (1-based): 30 s, 60 s, 120 s, 240 s, then capped
/// at 5 min.
fn backoff_delay(consecutive_failures: u32) -> Duration {
    let steps = consecutive_failures.saturating_sub(1).min(8);
    BACKOFF_BASE.saturating_mul(1u32 << steps).min(BACKOFF_CAP)
}

// ── Pass wiring ───────────────────────────────────────────────────────────

/// Everything one [`TrunkQueueProbe::run_pass`] borrows. Bundled so the
/// call site in `merge_poller::spawn_loop` (already threading a long
/// argument list) stays readable.
pub struct TrunkSweepContext<'a> {
    pub contract_fetcher: &'a dyn crate::queue_ci_contract::ContractFetcher,
    pub work_db: &'a WorkDb,
    pub publisher: &'a dyn ExecutionPublisher,
    pub api: &'a dyn TrunkQueueApi,
}

/// Outcome of one pass, for logging, metrics, and tests.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct TrunkSweepOutcome {
    /// `getQueue` calls issued this pass.
    pub queues_probed: usize,
    /// `getSubmittedPullRequest` calls issued this pass.
    pub entry_lookups: usize,
    /// Merging-UI column writes that actually moved a task's stored state.
    pub state_writes: usize,
    /// Intents retired to a terminal status this pass.
    pub intents_retired: usize,
    /// Trunk calls that failed (queue probes and entry lookups alike).
    pub probe_failures: usize,
    /// Attention items filed this pass.
    pub attentions_filed: usize,
    /// Trunk queue evictions handed to `ci_watch::on_trunk_queue_eviction_detected`
    /// that flipped the parent to `blocked: ci_failure` this pass. Counts
    /// only evictions classified as a genuine test failure.
    pub evictions_detected: usize,
    /// Trunk queue evictions this pass that Trunk raised *before testing* —
    /// it could not construct the merge — and which were therefore kept out
    /// of the CI ledger entirely.
    pub merge_side_evictions: usize,
    /// `submitPullRequest` calls issued this pass to auto-resubmit an
    /// intent whose eviction/conflict fix landed.
    pub resubmits: usize,
    /// `cancelPullRequest` calls issued this pass for an intent superseded
    /// by a mid-queue conflict.
    pub queue_cancellations: usize,
}

impl TrunkSweepOutcome {
    /// Whether this pass did anything worth an info-level log line.
    pub fn is_noteworthy(&self) -> bool {
        self.state_writes > 0
            || self.intents_retired > 0
            || self.probe_failures > 0
            || self.attentions_filed > 0
            || self.evictions_detected > 0
            || self.merge_side_evictions > 0
            || self.resubmits > 0
            || self.queue_cancellations > 0
    }
}

/// One queue's identity: exactly the pair `getQueue` is addressed by.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct QueueKey {
    repo: String,
    target_branch: String,
}

/// Consecutive-failure bookkeeping for one queue. Split out of
/// [`QueueRuntime`] so each struct stays a single concern (and under the
/// repo's giant-struct threshold).
#[derive(Debug, Default)]
struct QueueFailureState {
    consecutive_failures: u32,
    /// When the current unbroken run of failures started. `None` while the
    /// queue is healthy.
    unreachable_since: Option<Instant>,
    unreachable_attention_filed: bool,
    auth_attention_filed: bool,
}

impl QueueFailureState {
    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Per-queue runtime state. Purely in-memory and best-effort, exactly like
/// [`crate::PrPollSchedule`]: it is rebuilt from the DB's own
/// active-intent list on every pass, so a restart costs at most one
/// re-filed attention item and one early probe — never a lost transition.
#[derive(Debug)]
struct QueueRuntime {
    next_due_at: Instant,
    failure: QueueFailureState,
    /// The non-`RUNNING` queue state an attention item has already been
    /// filed for. `None` while the queue is `RUNNING` — that is what makes
    /// the item one-per-episode rather than one-per-sweep.
    queue_state_attention: Option<TrunkQueueState>,
    /// When the `listPullRequests` reconciliation backstop is next due for
    /// this queue. Independent of `next_due_at`'s point-probe cadence.
    next_reconcile_due_at: Instant,
    /// The `since` cursor for the next reconciliation call — the wall-clock
    /// time (RFC 3339) the previous one ran, or `None` before the first.
    last_reconciled_since: Option<String>,
}

impl QueueRuntime {
    /// A newly-discovered queue is due immediately: the merge click that
    /// created its first intent should surface a queue position within
    /// seconds, not after a full tier interval. The reconciliation
    /// backstop is not: it exists to catch what the point probes missed,
    /// so a queue with no prior observations has nothing to reconcile yet.
    fn due_at(now: Instant) -> Self {
        Self {
            next_due_at: now,
            failure: QueueFailureState::default(),
            queue_state_attention: None,
            next_reconcile_due_at: now + RECONCILE_INTERVAL,
            last_reconciled_since: None,
        }
    }
}

/// The Trunk-side merge-queue observer. Holds only cadence/backoff/
/// attention-dedup state plus the eviction-evidence seam; everything durable
/// lives in the DB.
pub struct TrunkQueueProbe {
    queues: HashMap<QueueKey, QueueRuntime>,
    /// How an eviction's cause is discovered. A seam rather than direct
    /// shell-outs so the unit tests stay hermetic: both channels reach
    /// outside the process (`bk`, `gh`), and a poller test that spawned
    /// them would, on a developer machine with an authenticated `gh`, make
    /// live network calls against whatever repo the fixture names.
    evidence: Arc<dyn TrunkEvictionEvidence>,
    /// Where an eviction caused by a merge conflict is sent to be fixed.
    /// `None` leaves such an eviction to the regular conflict sweep, which
    /// only acts once GitHub itself reports the PR conflicting.
    conflict_lane: Option<Arc<dyn ConflictHandling>>,
}

impl std::fmt::Debug for TrunkQueueProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TrunkQueueProbe").field("queues", &self.queues).finish()
    }
}

impl Default for TrunkQueueProbe {
    fn default() -> Self {
        Self {
            queues: HashMap::new(),
            evidence: Arc::new(CliEvictionEvidence),
            conflict_lane: None,
        }
    }
}

impl TrunkQueueProbe {
    pub fn new() -> Self {
        Self::default()
    }

    /// A probe whose GitHub and CI reads are supplied by the caller. This is
    /// the test seam: production always wants [`CliEvictionEvidence`].
    pub fn with_evidence(evidence: Arc<dyn TrunkEvictionEvidence>) -> Self {
        Self {
            queues: HashMap::new(),
            evidence,
            conflict_lane: None,
        }
    }

    /// Send evictions caused by a merge conflict to `lane` for remediation.
    pub fn with_conflict_lane(mut self, lane: Arc<dyn ConflictHandling>) -> Self {
        self.conflict_lane = Some(lane);
        self
    }

    /// When [`Self::run_pass`] next has something to do. Never later than
    /// [`IDLE_RESCAN_INTERVAL`], so a fresh merge intent is discovered
    /// promptly even when nothing is currently tracked; a backed-off queue
    /// simply gets skipped by the pass until its own due time arrives.
    pub fn next_wake_at(&self, now: Instant) -> Instant {
        let idle = now + IDLE_RESCAN_INTERVAL;
        self.queues
            .values()
            .map(|runtime| runtime.next_due_at)
            .min()
            .map_or(idle, |due| due.min(idle))
    }

    /// Run one pass. `now` is injected rather than read from the clock so
    /// tests can exercise the cadence tiers, the backoff ladder, and the
    /// 15-minute unreachable threshold without sleeping.
    pub async fn run_pass(&mut self, ctx: &TrunkSweepContext<'_>, now: Instant) -> TrunkSweepOutcome {
        let mut outcome = TrunkSweepOutcome::default();
        let intents = match ctx.work_db.list_active_trunk_merge_intents() {
            Ok(intents) => intents,
            Err(err) => {
                tracing::warn!(?err, "trunk queue poller: failed to list active merge intents");
                return outcome;
            }
        };

        // `BTreeMap` (not `HashMap`): probe order across queues is then
        // deterministic, which keeps the tests — and any trace read
        // afterwards — reproducible. `BTreeSet` likewise for the products
        // touched this pass, so the renumbering pass below runs in a
        // reproducible order too.
        let mut groups: BTreeMap<QueueKey, Vec<ActiveTrunkMergeIntent>> = BTreeMap::new();
        let mut product_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for intent in intents {
            product_ids.insert(intent.product_id.clone());
            if is_terminal_task_status(&intent.task_status) && !still_owes_withdrawal(ctx, &intent) {
                retire_moot_intent(ctx, &intent, &mut outcome);
                continue;
            }
            let key = QueueKey {
                repo: intent.intent.repo.clone(),
                target_branch: intent.intent.target_branch.clone(),
            };
            groups.entry(key).or_default().push(intent);
        }

        // Idle off: a queue with no active intents stops being polled at
        // all, and forgetting its runtime state means the next intent for
        // it probes immediately instead of inheriting a stale backoff.
        self.queues.retain(|key, _| groups.contains_key(key));

        for (key, members) in groups {
            let due = self
                .queues
                .entry(key.clone())
                .or_insert_with(|| QueueRuntime::due_at(now))
                .next_due_at;
            if due > now {
                continue;
            }
            self.probe_queue(ctx, &key, &members, now, &mut outcome).await;
        }

        // Mirrors `merge_poller::renumber_merge_queue`'s "recompute the
        // whole product's ranking after every probe-driven write" shape
        // for the Trunk path — see `renumber_trunk_merge_queue`'s doc
        // comment for why it can't just call that function directly.
        for product_id in product_ids {
            renumber_trunk_merge_queue(ctx, &product_id, &mut outcome).await;
        }
        outcome
    }

    /// One `getQueue` round trip for `key`, plus the per-member
    /// reconciliation it enables.
    async fn probe_queue(
        &mut self,
        ctx: &TrunkSweepContext<'_>,
        key: &QueueKey,
        members: &[ActiveTrunkMergeIntent],
        now: Instant,
        outcome: &mut TrunkSweepOutcome,
    ) {
        let Some(repo_ref) = trunk_repo_ref(&key.repo) else {
            tracing::error!(
                repo = %key.repo,
                target_branch = %key.target_branch,
                intents = members.len(),
                "trunk queue poller: intent carries a repo slug that is not `owner/name`; parking this queue",
            );
            self.set_next_due(key, now + BACKOFF_CAP);
            return;
        };

        // Run independently of whether `getQueue` below succeeds: a queue
        // whose `getQueue` is persistently failing (or backed off to the
        // 5-minute cap) is exactly the condition the backstop exists to
        // cover, so it can't be gated on that call's own success.
        self.reconcile_missed_transitions(ctx, key, &repo_ref, members, now, outcome)
            .await;

        outcome.queues_probed += 1;
        let request = GetQueueRequest::new(repo_ref.clone(), key.target_branch.clone());
        let queue = match ctx.api.get_queue(&request).await {
            Ok(queue) => queue,
            Err(err) => {
                self.record_queue_failure(ctx, key, members, &err, now, outcome).await;
                // Same reasoning as `reconcile_missed_transitions` above: the
                // stalled-resubmit age check reads only `member.intent` and
                // the DB, never this failed `getQueue` response, so a
                // persistently-failing (or backed-off-to-the-cap) queue must
                // not stop a six-hour-stranded intent from getting flagged.
                // Run it here on the failure exit; the success path still
                // reaches its member-loop copy of this call further down,
                // which additionally has the fresh `queue` snapshot to
                // confirm the entry is genuinely still gone rather than
                // live again.
                for member in members {
                    if already_resolved_terminal(member) {
                        maybe_file_stalled_resubmit_attention(ctx, member, outcome).await;
                    }
                }
                return;
            }
        };

        if let Some(runtime) = self.queues.get_mut(key) {
            runtime.failure.clear();
        }
        self.reconcile_queue_state_attention(ctx, key, members, &queue, outcome)
            .await;
        // Cloned rather than borrowed so the member loop below doesn't hold
        // an immutable borrow of `self` across the `&mut self` cadence write
        // that follows it.
        let evidence = Arc::clone(&self.evidence);
        let conflict_lane = self.conflict_lane.clone();

        // Position is the 1-based index into the queue as a whole (not
        // just the entries Boss tracks), matching the GitHub path's
        // `mergeQueueEntry.position` convention that `MergeQueueDetail`
        // renders as `#n`. First occurrence wins if Trunk ever reports a
        // PR twice.
        let mut by_pr_number: HashMap<u64, (i64, &TrunkPullRequest)> = HashMap::new();
        for (index, entry) in queue.enqueued_pull_requests.iter().enumerate() {
            by_pr_number
                .entry(entry.pr_number)
                .or_insert(((index + 1) as i64, entry));
        }

        let mut tier = TrunkPollTier::Pending;
        for member in members {
            // Checked before the queue-membership lookup below: a conflict
            // detected mid-queue sets this sentinel while the entry is
            // still LIVE in `enqueuedPullRequests`, so if this check ran
            // after the lookup the live-entry arm would win every time,
            // overwrite the sentinel with Trunk's observed state via
            // `record_observed_state`, and `cancelPullRequest` would never
            // fire. Cancelling first and `continue`-ing also skips writing
            // a live-entry snapshot for a slot the conflict resolver now
            // owns.
            if is_superseded_by_conflict(member) {
                cancel_intent(
                    ctx,
                    member,
                    &repo_ref,
                    &key.target_branch,
                    "conflict supersede",
                    outcome,
                )
                .await;
                continue;
            }
            if is_withdrawing(member) {
                if cancel_intent(ctx, member, &repo_ref, &key.target_branch, "withdraw", outcome)
                    .await
                    .is_gone()
                {
                    retire_withdrawn_intent(ctx, evidence.as_ref(), member, outcome).await;
                }
                continue;
            }
            // Same ordering reason: a held entry may still be live in the
            // queue, and observing it must not replace the hold.
            if is_held_for_review(member) {
                withdraw_held_intent(ctx, evidence.as_ref(), member, &repo_ref, &key.target_branch, outcome).await;
                continue;
            }
            let observed = match by_pr_number.get(&(member.intent.pr_number as u64)) {
                Some((position, entry)) if !is_terminal_trunk_state(&entry.state) => {
                    write_live_entry(ctx, member, entry, *position, &queue.state, outcome).await;
                    Some(entry.state.clone())
                }
                // Terminal state reported inline. Trunk's live queue
                // shouldn't carry one, but resolving it here rather than
                // waiting for it to disappear costs nothing and closes the
                // window where a failed/cancelled entry keeps rendering as
                // a healthy queue member.
                Some((_, entry)) => {
                    apply_resolved_state(ctx, evidence.as_ref(), conflict_lane.as_deref(), member, entry, outcome)
                        .await;
                    Some(entry.state.clone())
                }
                // The eviction/conflict fix landed — `ci_watch::on_ci_resolved`
                // or `conflict_watch::on_resolved` flipped the sentinel once
                // the revision came to rest and the PR read healthy again.
                // Resubmit; a success clears the sentinel so the arm above
                // picks the entry back up on the next `getQueue` response.
                None if is_awaiting_resubmit(member) => {
                    resubmit_intent(ctx, evidence.as_ref(), member, &repo_ref, &key.target_branch, outcome).await;
                    None
                }
                // Already resolved on an earlier pass and deliberately
                // left `active` (an eviction awaiting remediation). Its
                // terminal state cannot change while it is out of the
                // queue, and a resubmit puts it back in
                // `enqueuedPullRequests` — where the arm above picks it up
                // — so re-asking every cycle would buy nothing and never
                // stop.
                //
                // This is also the arm a stranded intent lands in forever,
                // silently, which is why the age-bounded backstop lives
                // here: this is the exact point at which the poller decides
                // there is nothing to do, and "nothing to do" past a bound
                // with nothing remediating is the shape of a stall.
                None if already_resolved_terminal(member) => {
                    maybe_file_stalled_resubmit_attention(ctx, member, outcome).await;
                    None
                }
                // Publishing the draft flips this to awaiting resubmit.
                None if is_submit_failed(member) || is_awaiting_publication(member) => None,
                None => {
                    resolve_missing_entry(
                        ctx,
                        evidence.as_ref(),
                        conflict_lane.as_deref(),
                        member,
                        &repo_ref,
                        &key.target_branch,
                        outcome,
                    )
                    .await
                }
            };
            if observed.as_ref().is_some_and(is_fast_tier_state) {
                tier = TrunkPollTier::Testing;
            }
        }

        self.set_next_due(key, now + tier.interval());
        tracing::debug!(
            repo = %key.repo,
            target_branch = %key.target_branch,
            queue_state = %String::from(queue.state.clone()),
            enqueued = queue.enqueued_pull_requests.len(),
            tracked = members.len(),
            ?tier,
            "trunk queue poller: queue probed",
        );
    }

    fn set_next_due(&mut self, key: &QueueKey, at: Instant) {
        if let Some(runtime) = self.queues.get_mut(key) {
            runtime.next_due_at = at;
        }
    }

    /// The low-frequency `listPullRequests since=<last sweep>` backstop:
    /// catches a transition the point probes (`getQueue` plus a per-
    /// missing-entry `getSubmittedPullRequest`) missed entirely — e.g. an
    /// entry that both joined and left the real queue between two
    /// `getQueue` calls, so it never showed up as "present" or "newly
    /// missing" to either point probe. Runs at most once per
    /// [`RECONCILE_INTERVAL`] per queue, piggybacking on whatever cadence
    /// already calls [`Self::probe_queue`] rather than adding its own
    /// wakeup.
    async fn reconcile_missed_transitions(
        &mut self,
        ctx: &TrunkSweepContext<'_>,
        key: &QueueKey,
        repo_ref: &TrunkRepoRef,
        members: &[ActiveTrunkMergeIntent],
        now: Instant,
        outcome: &mut TrunkSweepOutcome,
    ) {
        let Some(runtime) = self.queues.get(key) else {
            return;
        };
        if runtime.next_reconcile_due_at > now {
            return;
        }
        let since = runtime.last_reconciled_since.clone();
        let evidence = Arc::clone(&self.evidence);
        let conflict_lane = self.conflict_lane.clone();
        // Stamped before the (possibly multi-page) round trip below, not
        // after: capturing it on return would leave a permanent gap for
        // anything Trunk concludes between this snapshot and the last
        // page landing.
        let observed_at =
            boss_engine_utils::iso8601::format_epoch_iso8601(boss_engine_utils::epoch_time::now_epoch_secs());

        // Walk every page `listPullRequests` reports: Trunk defaults
        // `take` to 50, and the very first call (no `since` yet, or a
        // `since` inherited from before an engine restart) can be an
        // unbounded list of the branch's PRs, so a tracked member's
        // terminal transition is very likely beyond page one. Capped so a
        // pathological queue can't wedge a sweep in an unbounded fetch
        // loop.
        let mut cursor: Option<String> = None;
        let mut succeeded = true;
        for _ in 0..RECONCILE_MAX_PAGES {
            let request = ListPullRequestsRequest::builder()
                .repo(repo_ref.clone())
                .target_branch(key.target_branch.clone())
                .maybe_since(since.clone())
                .maybe_cursor(cursor.take())
                .build();
            match ctx.api.list_pull_requests(&request).await {
                Ok(response) => {
                    for pr in &response.pull_requests {
                        if !is_terminal_trunk_state(&pr.state) {
                            continue;
                        }
                        if let Some(member) = members
                            .iter()
                            .find(|member| member.intent.pr_number as u64 == pr.pr_number)
                        {
                            apply_resolved_state(ctx, evidence.as_ref(), conflict_lane.as_deref(), member, pr, outcome)
                                .await;
                        }
                    }
                    match response.next_cursor {
                        Some(next) => cursor = Some(next),
                        None => break,
                    }
                }
                Err(err) => {
                    succeeded = false;
                    outcome.probe_failures += 1;
                    tracing::warn!(
                        repo = %key.repo,
                        target_branch = %key.target_branch,
                        error = %err,
                        "trunk queue poller: listPullRequests reconciliation failed",
                    );
                    break;
                }
            }
        }

        if let Some(runtime) = self.queues.get_mut(key) {
            runtime.next_reconcile_due_at = now + RECONCILE_INTERVAL;
            // Only advance the cursor past this window when every page of
            // it was actually examined — on failure, leaving the cursor
            // at its prior value (or `None`) means the next attempt
            // re-covers the window instead of silently skipping whatever
            // transition concluded inside it, which is the exact case
            // this backstop exists to catch.
            if succeeded {
                runtime.last_reconciled_since = Some(observed_at);
            }
        }
    }

    /// Account for a failed `getQueue`: back the queue off, and — once the
    /// failure run crosses [`UNREACHABLE_ATTENTION_AFTER`] — tell the
    /// operator once. A rejected token is called out immediately and
    /// separately: waiting 15 minutes to report "nothing can merge" would
    /// be the wrong trade once enforcement is on.
    async fn record_queue_failure(
        &mut self,
        ctx: &TrunkSweepContext<'_>,
        key: &QueueKey,
        members: &[ActiveTrunkMergeIntent],
        err: &TrunkError,
        now: Instant,
        outcome: &mut TrunkSweepOutcome,
    ) {
        outcome.probe_failures += 1;
        let is_auth = matches!(err, TrunkError::Auth(_));
        let (delay, file_unreachable, file_auth, failures) = {
            let Some(runtime) = self.queues.get_mut(key) else {
                return;
            };
            let failure = &mut runtime.failure;
            failure.consecutive_failures = failure.consecutive_failures.saturating_add(1);
            let delay = backoff_delay(failure.consecutive_failures);
            runtime.next_due_at = now + delay;

            let file_auth = is_auth && !failure.auth_attention_filed;
            failure.auth_attention_filed |= is_auth;

            let since = *failure.unreachable_since.get_or_insert(now);
            let file_unreachable = !failure.unreachable_attention_filed
                && now.saturating_duration_since(since) >= UNREACHABLE_ATTENTION_AFTER;
            failure.unreachable_attention_filed |= file_unreachable;
            (delay, file_unreachable, file_auth, failure.consecutive_failures)
        };

        tracing::warn!(
            repo = %key.repo,
            target_branch = %key.target_branch,
            consecutive_failures = failures,
            backoff_secs = delay.as_secs(),
            tracked = members.len(),
            error = %err,
            "trunk queue poller: getQueue failed; backing off",
        );

        if file_auth {
            let waiting = members.iter().filter(|member| is_waiting_member(member)).count();
            let owed = owed_withdrawals_note(members);
            file_queue_attention(
                ctx,
                members,
                QueueAttention {
                    kind: TRUNK_TOKEN_REJECTED_ATTENTION_KIND,
                    title: format!("Trunk API token rejected — merges for {} are stalled", key.repo),
                    body: format!(
                        "Trunk rejected Boss's API token while polling the merge queue for `{}` \
                         (target branch `{}`): {err}\n\n\
                         {waiting} merge(s) are waiting on this queue and none of them can progress \
                         until the token is replaced — run `boss engine trunk set-token`, then \
                         `boss engine trunk status` to confirm. Boss never falls back to \
                         `gh pr merge` for a `trunk_queue` product, so nothing is merging around \
                         the queue in the meantime.{owed}",
                        key.repo, key.target_branch
                    ),
                },
                outcome,
            )
            .await;
        }
        if file_unreachable {
            let waiting = members.iter().filter(|member| is_waiting_member(member)).count();
            let owed = owed_withdrawals_note(members);
            let minutes = UNREACHABLE_ATTENTION_AFTER.as_secs() / 60;
            file_queue_attention(
                ctx,
                members,
                QueueAttention {
                    kind: TRUNK_QUEUE_UNREACHABLE_ATTENTION_KIND,
                    title: format!("Trunk merge queue for {} is unreachable", key.repo),
                    body: format!(
                        "Boss has been unable to read the Trunk merge queue for `{}` (target branch \
                         `{}`) for over {minutes} minutes. Latest error: {err}\n\n\
                         {waiting} merge(s) are being tracked on this queue; their Merging-lane state \
                         is frozen at the last successful observation until Trunk responds again. \
                         The poller keeps retrying on a capped {cap}-minute backoff — no action is \
                         needed if this was a Trunk outage that has since recovered.{owed}",
                        key.repo,
                        key.target_branch,
                        cap = BACKOFF_CAP.as_secs() / 60,
                    ),
                },
                outcome,
            )
            .await;
        }
    }

    /// File (at most) one attention item per non-`RUNNING` episode, and
    /// re-arm when the queue recovers. A paused queue is a queue-level
    /// fact: reporting it per tracked card would be N copies of one
    /// problem.
    async fn reconcile_queue_state_attention(
        &mut self,
        ctx: &TrunkSweepContext<'_>,
        key: &QueueKey,
        members: &[ActiveTrunkMergeIntent],
        queue: &TrunkQueue,
        outcome: &mut TrunkSweepOutcome,
    ) {
        let should_file = {
            let Some(runtime) = self.queues.get_mut(key) else {
                return;
            };
            match &queue.state {
                TrunkQueueState::Running => {
                    runtime.queue_state_attention = None;
                    false
                }
                other => {
                    if runtime.queue_state_attention.as_ref() == Some(other) {
                        false
                    } else {
                        runtime.queue_state_attention = Some(other.clone());
                        true
                    }
                }
            }
        };
        if !should_file {
            return;
        }

        let state = String::from(queue.state.clone());
        let waiting = members.iter().filter(|member| is_waiting_member(member)).count();
        let owed = owed_withdrawals_note(members);
        tracing::warn!(
            repo = %key.repo,
            target_branch = %key.target_branch,
            queue_state = %state,
            waiting,
            "trunk queue poller: queue is not RUNNING while merges are enqueued",
        );
        file_queue_attention(
            ctx,
            members,
            QueueAttention {
                kind: TRUNK_QUEUE_NOT_RUNNING_ATTENTION_KIND,
                title: format!("Trunk queue for {} is {state} — {waiting} merge(s) waiting", key.repo),
                body: format!(
                    "The Trunk merge queue for `{}` (target branch `{}`) reports state **{state}**, \
                     not `RUNNING`, while {waiting} Boss-tracked merge(s) are enqueued.\n\n\
                     Queue administration lives in the Trunk web app, not in Boss — resume or drain \
                     the queue there. Tracked entries stay in the Merging lane and resume progressing \
                     on their own once the queue is `RUNNING` again; no merge has been lost.{owed}",
                    key.repo, key.target_branch,
                ),
            },
            outcome,
        )
        .await;
    }
}

// ── Per-member reconciliation ─────────────────────────────────────────────

/// Write the Merging-UI columns for an entry still live in the queue.
async fn write_live_entry(
    ctx: &TrunkSweepContext<'_>,
    member: &ActiveTrunkMergeIntent,
    entry: &TrunkPullRequest,
    position: i64,
    queue_state: &TrunkQueueState,
    outcome: &mut TrunkSweepOutcome,
) {
    if ended_since_snapshot(ctx, member) {
        return;
    }
    let state = String::from(entry.state.clone());
    // Seed `section_order` from whatever the last renumbering pass settled
    // on rather than this probe's raw `position` — see
    // `get_task_merge_queue_detail`'s doc comment for why re-deriving it
    // from `position` here would fight the renumbering pass on every
    // cycle once the two disagree.
    let previous_detail = ctx
        .work_db
        .get_task_merge_queue_detail(&member.intent.work_item_id)
        .ok()
        .flatten()
        .as_deref()
        .and_then(|json| parse_stored_trunk_queue_detail(Some(json)));
    let previous_section_order = previous_detail.as_ref().and_then(|detail| detail.section_order);
    let previous_queue_url = previous_detail.as_ref().and_then(|detail| detail.queue_url.as_deref());
    let previous_identity_matches = previous_detail.as_ref().is_some_and(|detail| {
        detail
            .repo
            .as_deref()
            .is_none_or(|repo| repo.eq_ignore_ascii_case(&member.intent.repo))
            && detail
                .target_branch
                .as_deref()
                .is_none_or(|branch| branch == member.intent.target_branch)
    });
    let cached_queue_url = ctx
        .work_db
        .get_trunk_queue_url(&member.intent.repo, &member.intent.target_branch)
        .ok()
        .flatten()
        .filter(|url| crate::trunk_merge::is_specific_trunk_queue_url(url));
    let previous_specific = previous_queue_url
        .filter(|url| crate::trunk_merge::is_specific_trunk_queue_url(url))
        .filter(|_| previous_identity_matches);
    let resolved_queue_url = cached_queue_url.as_deref().or(previous_specific);
    let detail = live_entry_detail_json(
        member,
        &state,
        position,
        queue_state,
        previous_section_order,
        resolved_queue_url,
    );
    match ctx.work_db.set_task_merge_queue_state(
        &member.intent.work_item_id,
        Some(MERGE_QUEUE_STATE_QUEUED),
        detail.as_deref(),
    ) {
        Ok(true) => {
            outcome.state_writes += 1;
            // The macOS app is push-only, so the write only reaches the
            // Merging lane via this event.
            // Only this task's merge-queue columns changed (runtime-class).
            ctx.publisher
                .publish_work_item_runtime_changed(
                    &member.product_id,
                    &member.intent.work_item_id,
                    "trunk_queue_state_updated",
                )
                .await;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id = %member.intent.work_item_id,
                ?err,
                "trunk queue poller: failed to write merge-queue columns",
            );
        }
    }
    record_observed_state(ctx, member, &state);
}

/// Build the `merge_queue_detail` blob for a live Trunk entry.
///
/// A superset of the GitHub path's `{position, state, enqueued_at,
/// section_order}` — `MergeQueueDetail.parse` in the macOS app reads keys
/// by name and ignores the rest, so `source`/`queue_state` are additive
/// and a pre-task-8 app renders position + clock rather than breaking.
///
/// `section_order` is the queue position: without it `mergingSection()`
/// sorts every Trunk card at `.max` and the lane is unordered.
/// `previous_section_order` — the value the last renumbering pass wrote,
/// if any — is carried forward as-is so this write doesn't reintroduce a
/// stale provisional value on every cycle; a brand-new entry with no
/// stored value yet falls back to `position`, corrected to the canonical
/// per-product ranking by [`renumber_trunk_merge_queue`] right after.
fn live_entry_detail_json(
    member: &ActiveTrunkMergeIntent,
    state: &str,
    position: i64,
    queue_state: &TrunkQueueState,
    previous_section_order: Option<i64>,
    queue_url: Option<&str>,
) -> Option<String> {
    serde_json::to_string(&serde_json::json!({
        "source": "trunk",
        "state": state,
        "position": position,
        "enqueued_at": enqueued_at(member),
        "queue_state": String::from(queue_state.clone()),
        "section_order": previous_section_order.unwrap_or(position),
        "queue_url": queue_url,
        // Additive, ignored by the macOS app's `MergeQueueDetail.parse`
        // (same forward-compat contract as `source`/`queue_state` above).
        // Carried so `renumber_trunk_merge_queue` can group members by the
        // Trunk queue `position` was actually observed in — see
        // `trunk_queue_sort_key`'s doc comment.
        "repo": member.intent.repo,
        "target_branch": member.intent.target_branch,
    }))
    .ok()
}

/// Fields pulled back out of a stored Trunk `merge_queue_detail` JSON blob
/// — the read-side counterpart to [`live_entry_detail_json`]'s write. Used
/// only by [`renumber_trunk_merge_queue`] to re-derive `section_order`
/// across every currently-queued Trunk member of a product while
/// preserving the rest of the blob's fields byte-for-byte in meaning
/// (`source`/`queue_state` included) — the reason this can't just call
/// `merge_poller::renumber_merge_queue` directly, whose rewritten blob
/// only knows the GitHub-native `{position, state, enqueued_at,
/// section_order}` shape and would silently drop `source`/`queue_state`.
#[derive(bon::Builder)]
#[builder(on(String, into))]
struct StoredTrunkQueueDetail {
    state: Option<String>,
    position: Option<i64>,
    enqueued_at: Option<String>,
    queue_state: Option<String>,
    section_order: Option<i64>,
    queue_url: Option<String>,
    repo: Option<String>,
    target_branch: Option<String>,
}

/// Parse a stored `merge_queue_detail` blob as a Trunk entry, or `None` if
/// it isn't one (unparsable, or `source != "trunk"` — a GitHub-native row,
/// which `list_queued_merge_queue_members` returns indiscriminately since
/// `merge_queue_state = "queued"` is shared between the two mechanisms).
fn parse_stored_trunk_queue_detail(json: Option<&str>) -> Option<StoredTrunkQueueDetail> {
    let parsed: serde_json::Value = json.and_then(|s| serde_json::from_str(s).ok())?;
    if parsed.get("source").and_then(|v| v.as_str()) != Some("trunk") {
        return None;
    }
    Some(StoredTrunkQueueDetail {
        state: parsed.get("state").and_then(|v| v.as_str()).map(str::to_owned),
        position: parsed.get("position").and_then(|v| v.as_i64()),
        enqueued_at: parsed.get("enqueued_at").and_then(|v| v.as_str()).map(str::to_owned),
        queue_state: parsed.get("queue_state").and_then(|v| v.as_str()).map(str::to_owned),
        section_order: parsed.get("section_order").and_then(|v| v.as_i64()),
        queue_url: parsed.get("queue_url").and_then(|v| v.as_str()).map(str::to_owned),
        repo: parsed.get("repo").and_then(|v| v.as_str()).map(str::to_owned),
        target_branch: parsed.get("target_branch").and_then(|v| v.as_str()).map(str::to_owned),
    })
}

/// Sort key for [`renumber_trunk_merge_queue`]: group by the `(repo,
/// target_branch)` queue the member's `position` was last observed in,
/// then order ascending by that `position` within the group. A product
/// can have intents against more than one Trunk queue at once (two repos,
/// or two target branches on one repo) — each queue's `position` is only
/// a 1-based index into *that* queue, so two members from different
/// queues can both legitimately report `position: 1`. Grouping by queue
/// first keeps those from interleaving; within one queue there is no
/// cross-probe staleness to correct for (`merge_poller::merge_queue_sort_key`
/// has to handle that, this doesn't) because every tracked member of one
/// Trunk queue is rewritten together from the same `getQueue` response
/// (`probe_queue`'s per-member loop), so `position` is always as fresh as
/// this pass itself. A missing queue identity or position (a member not
/// yet observed this pass) sorts after every present value; `task_id`
/// breaks ties deterministically.
fn trunk_queue_sort_key(detail: &StoredTrunkQueueDetail, task_id: &str) -> (u8, String, String, u8, i64, String) {
    let (queue_rank, repo, target_branch) = match (&detail.repo, &detail.target_branch) {
        (Some(repo), Some(target_branch)) => (0u8, repo.clone(), target_branch.clone()),
        _ => (1u8, String::new(), String::new()),
    };
    match detail.position {
        Some(position) => (queue_rank, repo, target_branch, 0, position, task_id.to_owned()),
        None => (queue_rank, repo, target_branch, 1, i64::MAX, task_id.to_owned()),
    }
}

/// Recompute a canonical `section_order` for every Trunk-sourced member of
/// `product_id` currently in the Merging lane (`merge_queue_state =
/// "queued"`), and re-broadcast for every member whose value actually
/// changed — the Trunk-shaped mirror of
/// [`crate::renumber_merge_queue`] the design calls for
/// (`trunk-merge-queue-integration-queue-backed-merges-merging-ui.md`
/// §"Queue state ingestion: polling").
///
/// `section_order` is not optional chrome: the macOS app's
/// `mergingSection()` sorts the lane by `MergeQueueDetail.parse(...)?
/// .sectionOrder ?? .max`, so a detail JSON without it ties every Trunk
/// card at `.max` and the lane goes unordered. Called once per product at
/// the end of every [`TrunkQueueProbe::run_pass`], after every queue that
/// product's members belong to has been probed, so it always sees this
/// pass's freshest positions.
async fn renumber_trunk_merge_queue(ctx: &TrunkSweepContext<'_>, product_id: &str, outcome: &mut TrunkSweepOutcome) {
    let renumber_ctx = crate::merge_queue_renumber::RenumberContext {
        work_db: ctx.work_db,
        publisher: ctx.publisher,
        product_id,
        log_context: "trunk queue poller",
        event: "trunk_queue_renumbered",
    };
    let writes = crate::merge_queue_renumber::renumber_section_order(
        &renumber_ctx,
        |member| {
            let detail = parse_stored_trunk_queue_detail(member.merge_queue_detail.as_deref())?;
            Some((member.task_id, detail))
        },
        trunk_queue_sort_key,
        // "Only touch what changed" — same invariant as
        // `merge_poller::renumber_merge_queue`.
        |detail, section_order| detail.section_order == Some(section_order),
        |detail, section_order| {
            serde_json::to_string(&serde_json::json!({
                "source": "trunk",
                "state": detail.state,
                "position": detail.position,
                "enqueued_at": detail.enqueued_at,
                "queue_state": detail.queue_state,
                "section_order": section_order,
                "queue_url": detail.queue_url,
                "repo": detail.repo,
                "target_branch": detail.target_branch,
            }))
            .ok()
        },
    )
    .await;
    outcome.state_writes += writes;
}

/// RFC 3339 rendering of when Boss submitted this PR to the queue.
///
/// Trunk's PR object carries no enqueue timestamp (only `stateChangedAt`,
/// which churns on every transition), so the intent's own `created_at` is
/// the stable "joined the queue at" fact — and for a Boss-submitted entry
/// it is the accurate one. Rendered as RFC 3339 because that is what the
/// app documents the field as, and what the GitHub path writes.
fn enqueued_at(member: &ActiveTrunkMergeIntent) -> Option<String> {
    member
        .intent
        .created_at
        .parse::<i64>()
        .ok()
        .map(boss_engine_utils::iso8601::format_epoch_iso8601)
}

/// Resolve an intent whose PR is no longer in `enqueuedPullRequests` — one
/// `getSubmittedPullRequest` for the terminal state it left for. Returns
/// the observed state, if any, so the caller can still tier on it.
async fn resolve_missing_entry(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    conflict_lane: Option<&dyn ConflictHandling>,
    member: &ActiveTrunkMergeIntent,
    repo: &TrunkRepoRef,
    target_branch: &str,
    outcome: &mut TrunkSweepOutcome,
) -> Option<TrunkPrState> {
    outcome.entry_lookups += 1;
    let lookup = TrunkPrLookup::new(
        repo.clone(),
        TrunkPrRef::new(member.intent.pr_number as u64),
        target_branch.to_owned(),
    );
    match ctx.api.get_submitted_pull_request(&lookup).await {
        Ok(pr) => {
            let state = pr.state.clone();
            apply_resolved_state(ctx, evidence, conflict_lane, member, &pr, outcome).await;
            Some(state)
        }
        Err(TrunkError::NotFound(detail)) => {
            // Trunk has no record of this PR on this branch. Not a
            // terminal state — retiring the intent on it would discard a
            // human's merge approval over an entry that may simply not be
            // visible yet. Left `active`; the task-terminal-status sweep
            // above is what stops this repeating forever.
            tracing::debug!(
                work_item_id = %member.intent.work_item_id,
                pr_number = member.intent.pr_number,
                detail,
                "trunk queue poller: PR absent from the queue and unknown to getSubmittedPullRequest",
            );
            None
        }
        Err(err) => {
            outcome.probe_failures += 1;
            tracing::warn!(
                work_item_id = %member.intent.work_item_id,
                pr_number = member.intent.pr_number,
                error = %err,
                "trunk queue poller: getSubmittedPullRequest failed; retrying next cycle",
            );
            None
        }
    }
}

/// Whether the design-plan signoff gate lets `member` go back into the queue.
///
/// Trunk's submit request names no head, so a PR carrying a Merge approval is
/// compared against its live GitHub head rather than the stored snapshot. A
/// refusal retires the intent; a failed read leaves the resubmit sentinel in
/// place for a later sweep.
async fn design_plan_allows_resubmit(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    member: &ActiveTrunkMergeIntent,
) -> bool {
    let work_item_id = &member.intent.work_item_id;
    let holds_approval = match ctx.work_db.project_plan_for_design_task(work_item_id).and_then(|plan| {
        let approved = plan.is_some_and(|plan| plan.review.merge_approval.is_some());
        Ok(approved && ctx.work_db.project_plan_merge_approval_enabled()?)
    }) {
        Ok(holds_approval) => holds_approval,
        Err(err) => {
            tracing::warn!(
                intent_id = %member.intent.id,
                %work_item_id,
                ?err,
                "trunk queue poller: could not read the design plan approval; leaving resubmit sentinel"
            );
            return false;
        }
    };
    let current_head = if holds_approval {
        let live_head = evidence
            .pr_snapshot(&member.intent.pr_url)
            .await
            .and_then(|probe| probe.head_ref_oid);
        if live_head.is_none() {
            tracing::warn!(
                intent_id = %member.intent.id,
                %work_item_id,
                "trunk queue poller: could not read the approved PR's live head; leaving resubmit sentinel"
            );
            return false;
        }
        live_head
    } else {
        ctx.work_db
            .get_pr_status_snapshot(work_item_id)
            .ok()
            .flatten()
            .and_then(|s| s.head_sha)
    };
    match ctx.work_db.design_plan_merge_signoff_allows_continuation(
        work_item_id,
        &member.intent.pr_url,
        current_head.as_deref().filter(|sha| !sha.is_empty()),
        ctx.publisher.feature_flag_enabled("background_coordinator"),
    ) {
        Ok(true) => true,
        Ok(false) => {
            ctx.work_db
                .clear_design_plan_merge_approval_logged(work_item_id, "trunk resubmit continuation refused");
            if let Err(err) = ctx.work_db.retire_trunk_merge_intent(&member.intent.id, "cancelled") {
                tracing::warn!(
                    intent_id = %member.intent.id,
                    %work_item_id,
                    ?err,
                    "trunk queue poller: could not retire the unapproved intent"
                );
            }
            if let Err(err) = ctx.work_db.set_task_merge_queue_state(work_item_id, None, None) {
                tracing::warn!(%work_item_id, ?err, "trunk queue poller: could not clear the merge queue state");
            }
            ctx.publisher
                .publish_work_item_changed(&member.product_id, work_item_id, "trunk_merge_signoff_review_required")
                .await;
            false
        }
        Err(err) => {
            tracing::warn!(
                intent_id = %member.intent.id,
                %work_item_id,
                ?err,
                "trunk queue poller: design plan signoff continuation check failed; leaving resubmit sentinel"
            );
            false
        }
    }
}

/// Auto-resubmit an intent whose eviction/conflict fix has landed
/// ([`is_awaiting_resubmit`]). On success, bumps `submit_count`, clears the
/// sentinel (so the live-tracking arm in [`TrunkQueueProbe::probe_queue`]
/// picks the entry back up once the next `getQueue` reports it), and
/// optimistically moves the card back into the Merging lane ahead of that
/// probe, via the same [`crate::trunk_merge::optimistic_pending_detail_json_for_task`]
/// shape `app::review::handle_merge_when_ready`'s initial-submit optimistic
/// write uses. On failure, the sentinel is left in place so the next
/// due cycle retries; Trunk's documented lack of rate limits is what makes
/// that an acceptable retry cadence rather than a backoff ladder of its own.
async fn resubmit_intent(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    member: &ActiveTrunkMergeIntent,
    repo: &TrunkRepoRef,
    target_branch: &str,
    outcome: &mut TrunkSweepOutcome,
) {
    if ended_since_snapshot(ctx, member) {
        return;
    }
    if !design_plan_allows_resubmit(ctx, evidence, member).await {
        return;
    }
    let request = SubmitPullRequestRequest::builder()
        .repo(repo.clone())
        .pr(TrunkPrRef::new(member.intent.pr_number as u64))
        .target_branch(target_branch)
        .build();
    ctx.work_db.observe_merge_lifecycle(
        &member.intent.work_item_id,
        MergeLedgerEvent::MergeAttempted,
        "trunk_resubmit",
    );
    match ctx.api.submit_pull_request(&request).await {
        Ok(()) => {
            outcome.resubmits += 1;
            match ctx.work_db.record_trunk_merge_intent_resubmit(&member.intent.id) {
                Ok(Some(_)) => {}
                // The request ended while the submit was in flight. Its
                // withdraw mark stands, so the next pass cancels the new
                // entry; the card must not go back to queued.
                Ok(None) => return,
                Err(err) => tracing::warn!(
                    intent_id = %member.intent.id,
                    work_item_id = %member.intent.work_item_id,
                    ?err,
                    "trunk queue poller: resubmit succeeded but failed to record submit_count",
                ),
            }
            let detail = crate::trunk_merge::optimistic_pending_detail_json_for_task(
                ctx.work_db,
                &member.intent.work_item_id,
                Some(&member.intent.repo),
                Some(&member.intent.target_branch),
            );
            match ctx.work_db.set_task_merge_queue_state(
                &member.intent.work_item_id,
                Some(MERGE_QUEUE_STATE_QUEUED),
                Some(&detail),
            ) {
                Ok(true) => {
                    outcome.state_writes += 1;
                    ctx.publisher
                        .publish_work_item_changed(
                            &member.product_id,
                            &member.intent.work_item_id,
                            "trunk_merge_resubmitted",
                        )
                        .await;
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(
                        work_item_id = %member.intent.work_item_id,
                        ?err,
                        "trunk queue poller: resubmit succeeded but optimistic merge_queue_state write failed",
                    );
                }
            }
            tracing::info!(
                work_item_id = %member.intent.work_item_id,
                pr_url = %member.intent.pr_url,
                "trunk queue poller: auto-resubmitted an evicted/conflict-superseded intent",
            );
        }
        Err(err) => {
            ctx.work_db.observe_merge_lifecycle_detail(
                &member.intent.work_item_id,
                MergeLedgerEvent::AttemptFailed,
                "trunk_resubmit_error",
                Some(&format!("{err:#}")),
            );
            outcome.probe_failures += 1;
            tracing::warn!(
                work_item_id = %member.intent.work_item_id,
                pr_url = %member.intent.pr_url,
                error = %err,
                "trunk queue poller: submitPullRequest (auto-resubmit) failed; retrying next cycle",
            );
        }
    }
}

/// Outcome of calling Trunk's `cancelPullRequest` for a standing intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueCancel {
    /// Trunk confirmed the live queue entry was cancelled.
    Cancelled,
    /// Trunk reported `NotFound` — the entry had already left the queue.
    AlreadyGone,
    /// Transport or API failure; the caller should retry on the next cycle.
    Failed,
}

impl QueueCancel {
    /// Whether the entry is confirmed absent from Trunk's queue.
    fn is_gone(self) -> bool {
        matches!(self, Self::Cancelled | Self::AlreadyGone)
    }
}

/// Pull an intent out of Trunk's queue — used both for entries superseded by
/// a mid-queue conflict ([`is_superseded_by_conflict`], where `conflict_watch`
/// owns advancing the sentinel to [`TRUNK_INTENT_AWAITING_RESUBMIT`]) and for
/// entries withdrawn after a red rebased head ([`is_withdrawing`], where the
/// caller retires the intent once [`QueueCancel::is_gone`] holds).
async fn cancel_intent(
    ctx: &TrunkSweepContext<'_>,
    member: &ActiveTrunkMergeIntent,
    repo: &TrunkRepoRef,
    target_branch: &str,
    reason: &str,
    outcome: &mut TrunkSweepOutcome,
) -> QueueCancel {
    let lookup = TrunkPrLookup::new(
        repo.clone(),
        TrunkPrRef::new(member.intent.pr_number as u64),
        target_branch.to_owned(),
    );
    match ctx.api.cancel_pull_request(&lookup).await {
        Ok(()) => {
            outcome.queue_cancellations += 1;
            tracing::info!(
                work_item_id = %member.intent.work_item_id,
                pr_url = %member.intent.pr_url,
                reason,
                "trunk queue poller: cancelled queue entry",
            );
            QueueCancel::Cancelled
        }
        Err(TrunkError::NotFound(_)) => {
            // Already left the queue (Trunk failed it independently, or a
            // human already cancelled it) — nothing left to cancel.
            tracing::debug!(
                work_item_id = %member.intent.work_item_id,
                pr_url = %member.intent.pr_url,
                reason,
                "trunk queue poller: cancelPullRequest found no live entry; already left the queue",
            );
            QueueCancel::AlreadyGone
        }
        Err(err) => {
            outcome.probe_failures += 1;
            tracing::warn!(
                work_item_id = %member.intent.work_item_id,
                pr_url = %member.intent.pr_url,
                reason,
                error = %err,
                "trunk queue poller: cancelPullRequest failed; retrying next cycle",
            );
            QueueCancel::Failed
        }
    }
}

/// Take a submission held for a review fix out of the queue, keeping the
/// intent so the settle step can have it submitted again. A failed cancel
/// leaves the hold stamped, so the next cycle retries.
///
/// If the request ended or the card finished during the hold, nothing will
/// release it, so the intent is retired once it is out of the queue. That
/// records a merge which beat the cancel on a finished card; a card still in
/// review is watched by the merge poller.
async fn withdraw_held_intent(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    member: &ActiveTrunkMergeIntent,
    repo: &TrunkRepoRef,
    target_branch: &str,
    outcome: &mut TrunkSweepOutcome,
) {
    let over = is_terminal_task_status(&member.task_status)
        || match ctx
            .work_db
            .active_merge_intent(&member.intent.work_item_id, &member.intent.pr_url)
        {
            Ok(request) => request.is_none(),
            Err(err) => {
                tracing::warn!(
                    work_item_id = %member.intent.work_item_id,
                    ?err,
                    "trunk queue poller: failed to read the held merge request; keeping it",
                );
                false
            }
        };
    if member.intent.last_trunk_state.as_deref() == Some(TRUNK_INTENT_HELD_FOR_REVIEW) {
        // The kill switch went off before the cancel landed: go back to
        // tracking the entry, which the next pass does.
        if !over && !ctx.work_db.review_fix_hold_withdraws_trunk_submission().unwrap_or(true) {
            if let Err(err) = ctx.work_db.forget_trunk_merge_intent_hold(&member.intent.id) {
                tracing::warn!(intent_id = %member.intent.id, ?err, "trunk queue poller: failed to drop review hold");
            }
            return;
        }
        if !cancel_intent(ctx, member, repo, target_branch, "review fix hold", outcome)
            .await
            .is_gone()
        {
            return;
        }
        // Not recorded if a submit landed while the cancel was in flight:
        // the entry may be live, so the next pass cancels again.
        match ctx
            .work_db
            .confirm_trunk_merge_intent_hold_cancel(&member.intent.id, member.intent.last_trunk_state_at.as_deref())
        {
            Ok(true) => {}
            Ok(false) => return,
            Err(err) => {
                tracing::warn!(intent_id = %member.intent.id, ?err, "trunk queue poller: failed to record hold cancel");
                return;
            }
        }
    }
    if over {
        retire_withdrawn_intent(ctx, evidence, member, outcome).await;
    }
}

/// Retire an intent whose entry has left the queue.
///
/// Nothing else watches the PR of a finished or archived card, so it is read
/// here first: a merge that beat the cancel is recorded, as the GitHub disarm
/// drain records it. A live card is watched by the merge poller, and a merge
/// observation on a deleted card is a no-op.
async fn retire_withdrawn_intent(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    member: &ActiveTrunkMergeIntent,
    outcome: &mut TrunkSweepOutcome,
) {
    let mut status = "cancelled";
    if !member.task_deleted && is_terminal_task_status(&member.task_status) {
        // Unreadable: keep the intent and ask again next cycle.
        let Some(snapshot) = evidence.pr_snapshot(&member.intent.pr_url).await else {
            return;
        };
        if matches!(snapshot.state, PrLifecycleState::Merged) {
            let candidate = PendingMergeCheck {
                work_item_id: member.intent.work_item_id.clone(),
                product_id: member.product_id.clone(),
                pr_url: member.intent.pr_url.clone(),
            };
            crate::sweep::mark_merged(ctx.work_db, ctx.publisher, None, &candidate, &snapshot).await;
            status = "merged";
        }
    }
    match ctx.work_db.retire_trunk_merge_intent(&member.intent.id, status) {
        Ok(true) => {
            outcome.intents_retired += 1;
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(
                intent_id = %member.intent.id,
                work_item_id = %member.intent.work_item_id,
                ?err,
                "trunk queue poller: failed to retire withdrawn trunk merge intent; retrying next cycle",
            );
        }
    }
}

/// Apply one observed Trunk state to an intent, routing the terminal ones.
async fn apply_resolved_state(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    conflict_lane: Option<&dyn ConflictHandling>,
    member: &ActiveTrunkMergeIntent,
    entry: &TrunkPullRequest,
    outcome: &mut TrunkSweepOutcome,
) {
    // The conflict lane owns this slot — either `conflict_watch` saw the PR
    // go CONFLICTING mid-queue, or `handle_trunk_queue_eviction` handed a
    // merge-side eviction over to it. A terminal Trunk state observed
    // afterwards is moot, and letting `record_observed_state` below run
    // would be actively harmful: it overwrites the sentinel with `failed`,
    // which `is_superseded_by_conflict` no longer matches, so
    // `conflict_watch::on_resolved` could never advance the intent to
    // `awaiting_resubmit` and the PR would never re-enter the queue. The
    // `probe_queue` loop guards its own live-entry arm the same way; this
    // covers the two routes that reach here without that check — the
    // `listPullRequests` reconciliation backstop and `resolve_missing_entry`.
    if is_superseded_by_conflict(member)
        || is_awaiting_resubmit(member)
        || is_withdrawing(member)
        || is_held_for_review(member)
    {
        return;
    }
    if ended_since_snapshot(ctx, member) {
        return;
    }
    // Per-episode dedup, computed before `record_observed_state` below:
    // Trunk's live queue snapshot can keep reporting an already-resolved
    // terminal entry inline on every sweep (see the `already_resolved_terminal`
    // doc comment used elsewhere for the missing-entry case). Gating on the
    // *episode's own discriminator* — not merely "was the last observed
    // state terminal" — means a genuinely new episode (a fresh eviction
    // carrying a new `stateChangedAt` on the same, or a different, entry
    // id) still gets through even though the intent's last recorded state
    // was already terminal from a prior episode; only a true repeat of the
    // same episode is skipped. Falls back to `"unknown"` when Trunk omits
    // `stateChangedAt` (see `handle_trunk_queue_eviction`), which still
    // gives at-least-once-per-entry-id dedup.
    let episode_discriminator = crate::ci_watch::trunk_eviction_discriminator(
        &entry.id,
        entry.state_changed_at.as_deref().unwrap_or("unknown"),
    );
    let already_handled_this_episode = ctx
        .work_db
        .ci_remediation_exists_for_head_sha_at_trigger(&member.intent.work_item_id, &episode_discriminator)
        .unwrap_or(false);
    let state = &entry.state;
    let state_str = String::from(state.clone());
    record_observed_state(ctx, member, &state_str);
    match state {
        // Terminal detection stays GitHub-side: the existing probe sees
        // the merged PR and runs the whole `mark_merged()` cascade, which
        // also clears the Merging-lane columns. All that is owed here is
        // retiring the intent so its dedup slot is freed.
        TrunkPrState::Merged => retire_intent(ctx, member, "merged", false, outcome).await,
        // A human ran `/trunk cancel`, the queue was drained, or Boss
        // cancelled the entry. Cancellation is a decision, not a failure:
        // no revision is spawned, the card just returns to Review.
        TrunkPrState::Cancelled => retire_intent(ctx, member, "cancelled", true, outcome).await,
        // Eviction. Which remediation it needs depends on WHY Trunk gave
        // up — a failed construction build and a failed *construction* are
        // both reported as `failed` — so the routing decision belongs to
        // `handle_trunk_queue_eviction`, which classifies first. Nothing is
        // logged or concluded here: this arm used to assert "on a test
        // failure" unconditionally, which is exactly the wrong conclusion
        // for the merge-side half of the traffic.
        TrunkPrState::Failed | TrunkPrState::PendingFailure => {
            if already_handled_this_episode {
                tracing::debug!(
                    work_item_id = %member.intent.work_item_id,
                    pr_url = %member.intent.pr_url,
                    state = %state_str,
                    "trunk queue poller: eviction episode already remediated; skipping",
                );
            } else {
                handle_trunk_queue_eviction(ctx, evidence, conflict_lane, member, entry, outcome).await;
            }
        }
        // A live state observed while the entry was missing from the queue
        // snapshot (a race between the two calls). Nothing to resolve —
        // the next cycle's `getQueue` reports it with a position again.
        _ => {}
    }
}

// ── Eviction cause classification ─────────────────────────────────────────

/// Why a Trunk queue entry left the queue in `failed` / `pending_failure`.
///
/// Trunk's REST payload carries no reason field at all — `TrunkPullRequest`
/// has no `reason`/`cause`/`error` — so the state alone cannot tell "the
/// combined build went red" from "Trunk could not even construct the merge".
/// Both arrive as `failed`, and routing on the state alone is what made a
/// merge conflict read as a CI failure: the CI ledger was handed an episode
/// with no failing build for a worker to point at, and the worker it
/// dispatched force-pushed an empty commit over the PR's contents.
///
/// The GitHub-native arm applies the equivalent filter in
/// `merge_poller::merge_queue::check_merge_queue_rebounce`, which drops
/// every dequeue whose `reason` is not `failed_checks`; this is that filter
/// for the Trunk arm, reconstructed from the channels that do carry a
/// reason.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TrunkEvictionCause {
    /// Trunk built the construction branch and the build failed — or nothing
    /// positively says otherwise. Routed to the CI ledger exactly as before:
    /// it is the only ledger that accepts off-head evidence, which a
    /// build on an ephemeral `trunk-merge/pr-<N>/*` branch is.
    TestFailure,
    /// The PR no longer merges into the queue's target branch (or conflicts
    /// with a sibling queued ahead of it), so Trunk never got as far as
    /// testing. Routed to the conflict lane, which owns the
    /// detect → resolve → resubmit chain for it.
    HeadConflict {
        evidence: String,
        colliding_pr: Option<u64>,
    },
    /// The PR is not pointed at the branch this queue merges into. Neither a
    /// rebase nor a code change fixes that, so no automated remediation is
    /// possible and none is attempted — the intent is retired and the
    /// operator is told.
    BaseBranchMismatch { pr_base: String },
}

impl TrunkEvictionCause {
    /// Short, stable label for logs and metrics.
    fn label(&self) -> &'static str {
        match self {
            TrunkEvictionCause::TestFailure => "test_failure",
            TrunkEvictionCause::HeadConflict { .. } => "head_conflict",
            TrunkEvictionCause::BaseBranchMismatch { .. } => "base_branch_mismatch",
        }
    }
}

/// `TrunkReadiness.git_hub_mergeability` values that positively assert the PR
/// does not merge into its base. Trunk mirrors GitHub's own mergeability
/// verdict here (the observed wire value on a healthy entry is the lowercased
/// `"mergeable"`), so the conflicting spellings of both GitHub's GraphQL
/// `mergeable` enum and its REST `mergeable_state` are accepted.
///
/// Deliberately a positive allowlist rather than `!= "mergeable"`: anything
/// unrecognised — `"unknown"`, `"checking"`, a value Trunk adds later —
/// is *inconclusive*, not evidence of a conflict, and must fall through to
/// the unchanged [`TrunkEvictionCause::TestFailure`] arm.
fn is_conflicting_mergeability(raw: &str) -> bool {
    const CONFLICTING: [&str; 5] = ["conflicting", "conflict", "dirty", "not_mergeable", "unmergeable"];
    CONFLICTING.iter().any(|marker| raw.eq_ignore_ascii_case(marker))
}

/// Classify an eviction from the facts already in hand, with no extra network
/// call. Returns `None` when the payload is inconclusive, which is the only
/// case that justifies consulting the `trunk-io[bot]` comment.
///
/// `has_build_evidence` wins outright and is checked first: a failing
/// `trunk-merge/pr-<N>/*` build is episode-scoped proof that Trunk *did* get
/// as far as testing, whereas `readiness` is a live snapshot with no episode
/// attached — the target branch moving after a genuine test failure would
/// otherwise flip a real CI failure into the conflict lane and lose the
/// failing build.
fn classify_trunk_eviction_from_payload(
    entry: &TrunkPullRequest,
    target_branch: &str,
    has_build_evidence: bool,
) -> Option<TrunkEvictionCause> {
    if has_build_evidence {
        return Some(TrunkEvictionCause::TestFailure);
    }
    let readiness = entry.readiness.as_ref();
    // Base-branch mismatch first: it is the more specific diagnosis, and a
    // PR pointed at the wrong branch will usually *also* look unmergeable.
    // Both channels are checked — `pr_base_branch` is present on the entry
    // itself, so this still fires when Trunk omits `readiness` entirely.
    let base_mismatches = entry
        .pr_base_branch
        .as_deref()
        .is_some_and(|base| !base.eq_ignore_ascii_case(target_branch));
    if base_mismatches || readiness.is_some_and(|r| !r.does_base_branch_match) {
        return Some(TrunkEvictionCause::BaseBranchMismatch {
            pr_base: entry
                .pr_base_branch
                .clone()
                .unwrap_or_else(|| "<unreported>".to_owned()),
        });
    }
    if let Some(mergeability) = readiness.map(|r| r.git_hub_mergeability.as_str())
        && is_conflicting_mergeability(mergeability)
    {
        return Some(TrunkEvictionCause::HeadConflict {
            evidence: format!("Trunk readiness reported `gitHubMergeability: {mergeability}`"),
            colliding_pr: None,
        });
    }
    None
}

/// What a `trunk-io[bot]` comment's prose says about why Trunk could not
/// start testing. Trunk's own text distinguishes the two causes cleanly —
/// a genuine head-vs-base conflict says "because there was a merge
/// conflict"; a sibling-in-queue rejection names the colliding PR ("because
/// it conflicted with #N. To resolve, wait for #N to merge, or rebase or
/// stack on top of #N and resubmit."). Both are merge conflicts and route
/// to the conflict lane without consuming CI budget; naming the sibling PR
/// lets the conflict revision know which queued change collided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BotCommentClass {
    /// The comment names a real conflict against the target branch. This is
    /// authoritative — Trunk read it straight off GitHub before ever
    /// enqueuing the merge — so it routes to the conflict lane without
    /// consulting mergeability at all.
    VsBaseConflict,
    /// The comment names a colliding sibling entry in the same batch. This is
    /// still a merge conflict (against a change queued just ahead), so it
    /// routes to the conflict lane with the colliding PR number preserved for
    /// the revision prompt, without consuming CI budget.
    SiblingInQueue { colliding_pr: Option<u64> },
    /// The comment asserts *some* pre-testing failure ("could not start
    /// testing" / "merge conflict") without matching either specific
    /// pattern above — a wording Trunk has not been observed to use, or a
    /// future change to its prose. Not enough to route on its own; the
    /// caller must consult GitHub's live mergeability.
    Ambiguous,
}

/// Generic fallback markers: a pre-testing failure is asserted, but the
/// comment matches neither [`BotCommentClass::VsBaseConflict`] nor
/// [`BotCommentClass::SiblingInQueue`]'s specific phrasing.
const AMBIGUOUS_MERGE_FAILURE_MARKERS: [&str; 2] = ["could not start testing", "merge conflict"];

/// Extract the PR number immediately following `"conflicted with #"` in a
/// lowercased Trunk bot comment.
fn extract_sibling_pr_number(lowered: &str) -> Option<u64> {
    let after = lowered.split("conflicted with #").nth(1)?;
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Classify a `trunk-io[bot]` comment body's prose, returning `None` when it
/// asserts no pre-testing failure at all.
///
/// Comment text is the *corroborating* channel, never the sole input: it is
/// consulted only after [`classify_trunk_eviction_from_payload`] came back
/// inconclusive AND the Buildkite search found no failing construction build.
/// That second condition is the load-bearing one — "no failed
/// `trunk-merge/pr-<N>/*` build exists" is itself the signature of an
/// eviction that never reached testing, so the comment is only ever being
/// asked to name a cause we already have independent structural evidence
/// for, not to establish one from prose. It is needed because the structured
/// channel is not guaranteed: Trunk may omit `readiness` on a terminal
/// entry, and its `gitHubMergeability` snapshot is not episode-scoped.
fn classify_bot_comment(body: &str) -> Option<BotCommentClass> {
    let lowered = body.to_ascii_lowercase();
    if lowered.contains("because there was a merge conflict") {
        return Some(BotCommentClass::VsBaseConflict);
    }
    if lowered.contains("conflicted with #") {
        return Some(BotCommentClass::SiblingInQueue {
            colliding_pr: extract_sibling_pr_number(&lowered),
        });
    }
    if AMBIGUOUS_MERGE_FAILURE_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker))
    {
        return Some(BotCommentClass::Ambiguous);
    }
    None
}

/// The `trunk-io[bot]` login, as it appears in `gh api` comment payloads.
const TRUNK_BOT_LOGIN: &str = "trunk-io[bot]";

/// The external channels an eviction's cause is read from. All of them leave
/// the process, so they sit behind a trait: [`CliEvictionEvidence`] in
/// production, a stub in tests.
#[async_trait]
pub trait TrunkEvictionEvidence: Send + Sync {
    /// Failing jobs from the `trunk-merge/pr-<N>/*` construction build, if
    /// Trunk got far enough to produce one. Empty on any failure — including
    /// "no such build", which is itself the signature of an eviction that
    /// never reached testing.
    async fn failing_construction_build(&self, pr_number: u64) -> Vec<RequiredCheckFailure>;

    /// The newest `trunk-io[bot]` comment body on the PR, which is where
    /// Trunk states the eviction reason in prose. `None` when unavailable.
    async fn newest_trunk_bot_comment(&self, repo: &str, pr_number: i64) -> Option<String>;

    /// GitHub's own *live* mergeability for `pr_url` — never a cached
    /// snapshot — retried past a transient `UNKNOWN`. See
    /// [`crate::conflict_stop_gate::verify_mergeability_live`], which this
    /// wraps: the same "never treat UNKNOWN as mergeable" discipline
    /// `conflict_stop_gate` already enforces for the Stop-verification path
    /// (mono#1531 / mono#1398 / mono#1764), reused here rather than
    /// reimplemented so the two call sites can't diverge again.
    async fn live_mergeability(&self, pr_url: &str) -> ConflictClearance;

    /// A fresh read of the PR itself — branch names, SHAs, labels and
    /// lifecycle state — which the conflict lane needs to open an attempt
    /// for an evicted PR. `None` when GitHub could not be read.
    async fn pr_snapshot(&self, pr_url: &str) -> Option<PrLifecycleProbe>;
}

/// Production evidence: shells out to `bk` and `gh`.
///
/// Deliberately untested end-to-end — neither binary is available and
/// authenticated in CI. Tests substitute the whole channel via
/// [`TrunkEvictionEvidence`] (same injection idea as
/// `ci_watch::fetch_and_store_log_excerpt`'s [`crate::ci_log_reader::CiLogReaderFactory`]).
/// The logic these methods wrap lives in pure, covered functions
/// ([`newest_trunk_bot_comment`], [`classify_bot_comment`], and
/// `boss_ci_log_reader`'s own parser); what is left here is argument
/// assembly and error swallowing.
pub struct CliEvictionEvidence;

#[async_trait]
impl TrunkEvictionEvidence for CliEvictionEvidence {
    async fn failing_construction_build(&self, pr_number: u64) -> Vec<RequiredCheckFailure> {
        match crate::ci_log_reader::find_trunk_merge_eviction_build(BK_BINARY, pr_number).await {
            Ok(Some(build)) => {
                tracing::info!(
                    pr_number,
                    pipeline = %build.pipeline_slug,
                    build_number = %build.build_number,
                    failed_jobs = build.failed_job_ids.len(),
                    "trunk queue poller: discovered Buildkite evidence for eviction",
                );
                crate::ci_watch::trunk_eviction_failures_from_build(&build)
            }
            Ok(None) => {
                tracing::debug!(
                    pr_number,
                    "trunk queue poller: no failed trunk-merge build found for eviction",
                );
                Vec::new()
            }
            Err(err) => {
                tracing::warn!(
                    pr_number,
                    ?err,
                    "trunk queue poller: failed to discover Buildkite evidence for eviction",
                );
                Vec::new()
            }
        }
    }

    async fn newest_trunk_bot_comment(&self, repo: &str, pr_number: i64) -> Option<String> {
        let path = format!("repos/{repo}/issues/{pr_number}/comments?per_page=100");
        let output = boss_github::gh_runner::gh_output(&["api", &path]).await.ok()?;
        if !output.status.success() {
            tracing::debug!(
                repo,
                pr_number,
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "trunk queue poller: gh api for the trunk-io[bot] comment failed; leaving the eviction unclassified",
            );
            return None;
        }
        newest_trunk_bot_comment(&output.stdout)
    }

    async fn live_mergeability(&self, pr_url: &str) -> ConflictClearance {
        let prober = CommandMergeProbe::new();
        conflict_stop_gate::verify_mergeability_live(
            &prober,
            pr_url,
            conflict_stop_gate::DEFAULT_UNKNOWN_RETRY_BACKOFF,
            None,
        )
        .await
    }

    async fn pr_snapshot(&self, pr_url: &str) -> Option<PrLifecycleProbe> {
        match CommandMergeProbe::new().probe(pr_url).await {
            Ok(snapshot) => Some(snapshot),
            Err(err) => {
                tracing::warn!(
                    pr_url,
                    ?err,
                    "trunk queue poller: could not read the evicted PR from GitHub",
                );
                None
            }
        }
    }
}

/// Pull the newest `trunk-io[bot]` comment body out of a
/// `GET /repos/{owner}/{repo}/issues/{n}/comments` response.
///
/// Pure so the shape handling is unit-testable without `gh`. GitHub returns
/// comments oldest-first, so the last bot comment is the newest — and Trunk
/// writes (or updates) its status comment synchronously with the eviction,
/// which is why the newest one is the relevant one.
fn newest_trunk_bot_comment(body: &[u8]) -> Option<String> {
    let parsed: serde_json::Value = serde_json::from_slice(body).ok()?;
    parsed
        .as_array()?
        .iter()
        .filter(|comment| comment["user"]["login"].as_str() == Some(TRUNK_BOT_LOGIN))
        .filter_map(|comment| comment["body"].as_str())
        .next_back()
        .map(str::to_owned)
}

/// The `bk` binary invoked to discover Buildkite evidence for a Trunk
/// eviction. Hardcoded on the production [`CliEvictionEvidence`] path —
/// tests never hit this constant because they inject
/// [`TrunkEvictionEvidence`] doubles instead (parallel to
/// `ci_watch`'s injectable [`crate::ci_log_reader::CiLogReaderFactory`]).
/// The pure JSON parser and an end-to-end fake-binary test cover the
/// discovery logic in `boss_ci_log_reader`.
const BK_BINARY: &str = "bk";

/// Classify a Trunk queue eviction, then route it to the ledger that can
/// actually remediate it.
///
/// Buildkite evidence is gathered first because its presence *is* the primary
/// classification signal, not merely prompt material: a failing
/// `trunk-merge/pr-<N>/*` build proves Trunk got as far as testing, and its
/// absence is the signature of an eviction that never did. The reason is then
/// pinned down by [`classify_trunk_eviction_from_payload`] and, only if that
/// is inconclusive, the corroborating `trunk-io[bot]` comment.
///
/// - [`TrunkEvictionCause::TestFailure`] → [`crate::ci_watch::on_trunk_queue_eviction_detected`],
///   which clears the Merging-lane columns itself on a freshly-detected
///   episode (mirroring [`snap_card_back_to_review`] below, but living
///   there rather than here because the decision of *whether* this is a
///   fresh episode — vs. an idempotent repeat, vs. budget-exhausted — is
///   made inside that call, not before it).
/// - [`TrunkEvictionCause::HeadConflict`] → the conflict lane (see
///   [`hand_eviction_to_conflict_lane`]). No `ci_remediations` row, so no CI
///   attempt budget is consumed.
/// - [`TrunkEvictionCause::BaseBranchMismatch`] → nothing automated is
///   possible; retire and tell the operator.
async fn handle_trunk_queue_eviction(
    ctx: &TrunkSweepContext<'_>,
    evidence: &dyn TrunkEvictionEvidence,
    conflict_lane: Option<&dyn ConflictHandling>,
    member: &ActiveTrunkMergeIntent,
    entry: &TrunkPullRequest,
    outcome: &mut TrunkSweepOutcome,
) {
    // Trunk should always send `stateChangedAt` on a terminal entry, but if
    // it ever omits it we must not silently drop the episode forever: a
    // `None` here still needs a discriminator, so fall back to a fixed
    // `"unknown"` marker. `on_trunk_queue_eviction_detected`'s idempotent
    // insert then dedups on `(work_item_id, "trunk:<id>@unknown")`, which
    // degrades to at-most-once-per-entry-id rather than per-episode — worse
    // than the normal key, but still visible to a human via the blocked
    // chore and remediation row instead of vanishing into a debug log.
    let state_changed_at = match entry.state_changed_at.as_deref() {
        Some(value) => value,
        None => {
            tracing::warn!(
                work_item_id = %member.intent.work_item_id,
                pr_url = %member.intent.pr_url,
                "trunk queue poller: eviction observed with no stateChangedAt; \
                 falling back to a one-shot per-entry-id key instead of dropping the episode",
            );
            "unknown"
        }
    };

    let failures = evidence
        .failing_construction_build(member.intent.pr_number as u64)
        .await;

    // Only the inconclusive-and-no-build case pays for the extra `gh` call:
    // a genuine test failure is already settled by the build evidence above.
    let cause = match classify_trunk_eviction_from_payload(entry, &member.intent.target_branch, !failures.is_empty()) {
        Some(cause) => cause,
        None => {
            // Bot comment is consulted only when Trunk's structured
            // readiness did *not* report a vs-base conflict.
            let bot_comment = evidence
                .newest_trunk_bot_comment(&member.intent.repo, member.intent.pr_number)
                .await;
            match bot_comment.as_deref().and_then(classify_bot_comment) {
                // Trunk's own prose is authoritative here: it read GitHub
                // directly before ever enqueuing the merge, so this routes
                // to the conflict lane without consulting mergeability at
                // all — no cached snapshot to go stale, no live probe to
                // race.
                Some(BotCommentClass::VsBaseConflict) => {
                    tracing::info!(
                        work_item_id = %member.intent.work_item_id,
                        pr_url = %member.intent.pr_url,
                        "trunk queue poller: bot comment names a vs-base merge conflict; routing to the \
                         conflict lane without consulting mergeability",
                    );
                    TrunkEvictionCause::HeadConflict {
                        evidence: "trunk-io[bot] comment named a merge conflict against the target branch".to_owned(),
                        colliding_pr: None,
                    }
                }
                // A sibling-in-queue collision is still a merge conflict
                // (against a change queued just ahead). Route to the conflict
                // lane with the colliding PR preserved so the revision knows
                // what collided, without consuming CI budget.
                Some(BotCommentClass::SiblingInQueue { colliding_pr }) => {
                    tracing::info!(
                        work_item_id = %member.intent.work_item_id,
                        pr_url = %member.intent.pr_url,
                        ?colliding_pr,
                        "trunk queue poller: bot comment names a sibling-in-queue merge conflict; \
                         routing to the conflict lane without consulting mergeability",
                    );
                    let evidence = match colliding_pr {
                        Some(pr) => format!("trunk-io[bot] comment named a merge conflict with queued PR #{pr}"),
                        None => {
                            "trunk-io[bot] comment named a merge conflict with a sibling PR in the queue".to_owned()
                        }
                    };
                    TrunkEvictionCause::HeadConflict { evidence, colliding_pr }
                }
                // Neither specific phrasing matched, so the comment alone
                // cannot decide this. Read GitHub's own *live* mergeability
                // — never a locally cached snapshot, and never a bare
                // `UNKNOWN` read as clean (`TrunkEvictionEvidence::
                // live_mergeability` factors the same discipline
                // `conflict_stop_gate` already enforces elsewhere).
                Some(BotCommentClass::Ambiguous) => {
                    match evidence.live_mergeability(&member.intent.pr_url).await {
                        ConflictClearance::StillConflicting {
                            raw_mergeable,
                            raw_merge_state_status,
                        } => {
                            tracing::info!(
                                work_item_id = %member.intent.work_item_id,
                                pr_url = %member.intent.pr_url,
                                raw_mergeable,
                                raw_merge_state_status,
                                "trunk queue poller: bot comment is ambiguous but live GitHub mergeability \
                                 is CONFLICTING; routing to the conflict lane",
                            );
                            TrunkEvictionCause::HeadConflict {
                                evidence: format!(
                                    "trunk-io[bot] comment named a pre-testing failure and live GitHub \
                                     mergeability is {raw_mergeable} ({raw_merge_state_status})"
                                ),
                                colliding_pr: None,
                            }
                        }
                        ConflictClearance::Cleared => {
                            tracing::info!(
                                work_item_id = %member.intent.work_item_id,
                                pr_url = %member.intent.pr_url,
                                "trunk queue poller: bot comment is ambiguous and live GitHub mergeability \
                                 is clean (sibling-in-queue); minting a queue-rejection revision",
                            );
                            TrunkEvictionCause::TestFailure
                        }
                        ConflictClearance::Indeterminate
                        | ConflictClearance::Merged
                        | ConflictClearance::ClosedUnmerged
                        | ConflictClearance::Unavailable => {
                            // A read that never resolves is not evidence of
                            // anything — least of all "safe to mint a CI
                            // revision". Leave the intent active and
                            // unclassified; the next sweep re-observes this
                            // same terminal entry and retries from scratch
                            // rather than guessing.
                            tracing::error!(
                                work_item_id = %member.intent.work_item_id,
                                pr_url = %member.intent.pr_url,
                                "trunk queue poller: bot comment is ambiguous and live GitHub mergeability \
                                 never resolved; refusing to classify this sweep, will retry",
                            );
                            return;
                        }
                    }
                }
                None => TrunkEvictionCause::TestFailure,
            }
        }
    };
    tracing::info!(
        work_item_id = %member.intent.work_item_id,
        pr_url = %member.intent.pr_url,
        state = %String::from(entry.state.clone()),
        cause = cause.label(),
        failing_builds = failures.len(),
        "trunk queue poller: entry left the queue; classified before routing",
    );

    ctx.work_db
        .observe_merge_lifecycle(&member.intent.work_item_id, MergeLedgerEvent::Dequeued, cause.label());

    match cause {
        TrunkEvictionCause::TestFailure => {
            // Last-instant defense against the "bogus revision wins the
            // race" pattern: only for a queue-rejection with no CI evidence
            // (a real failing build is settled already and must not be
            // overridden by an unrelated mergeability hiccup). One more live
            // read, immediately before minting — if GitHub now says
            // CONFLICTING, hand this off to the conflict lane instead of a
            // "Investigate merge-queue rejection" revision that would repeat
            // the incident this classifier exists to prevent. An
            // indeterminate or unavailable read deliberately falls through
            // to minting rather than stranding the eviction.
            if failures.is_empty()
                && let ConflictClearance::StillConflicting {
                    raw_mergeable,
                    raw_merge_state_status,
                } = evidence.live_mergeability(&member.intent.pr_url).await
            {
                tracing::info!(
                    work_item_id = %member.intent.work_item_id,
                    pr_url = %member.intent.pr_url,
                    raw_mergeable,
                    raw_merge_state_status,
                    "trunk queue poller: mint-time recheck found GitHub mergeability CONFLICTING; \
                     routing to the conflict lane instead of minting a queue-rejection revision",
                );
                hand_eviction_to_conflict_lane(
                    ctx,
                    evidence,
                    conflict_lane,
                    member,
                    &format!(
                        "mint-time mergeability recheck found GitHub mergeability {raw_mergeable} \
                         ({raw_merge_state_status})"
                    ),
                    None,
                    outcome,
                )
                .await;
                return;
            }
            let candidate = PendingMergeCheck {
                work_item_id: member.intent.work_item_id.clone(),
                product_id: member.product_id.clone(),
                pr_url: member.intent.pr_url.clone(),
            };
            if crate::ci_watch::on_trunk_queue_eviction_detected(
                ctx.work_db,
                crate::queue_ci_contract::DetectionContext {
                    publisher: ctx.publisher,
                    fetcher: ctx.contract_fetcher,
                },
                &candidate,
                None, // head branch not tracked on the intent; mirrors the GH rebounce production callsite
                &entry.id,
                state_changed_at,
                &failures,
            )
            .await
            {
                outcome.evictions_detected += 1;
            }
            // Design §"Failure surfacing": an evicted card leaves the
            // Merging lane. `on_trunk_queue_eviction_detected` clears the
            // columns itself on a freshly-inserted attempt, but it has exits
            // that clear nothing (idempotent discriminator, opt-out, an
            // overlapping conflict attempt) — and on those the card would
            // keep rendering a "queued"/"Testing" badge for a PR that is
            // provably out of the queue. `preserve_merge_queue_state` means no
            // later GitHub sweep would ever correct it.
            //
            // Unconditional and idempotent: after the first pass this is a
            // same-value no-op via `set_task_merge_queue_state`'s change
            // guard, which matters because the non-inserting exits above
            // (e.g. the no-failing-checks refusal) leave
            // `already_handled_this_episode` false, so `apply_resolved_state`
            // re-routes here on every sweep rather than once per episode.
            // This also makes all three `TrunkEvictionCause` arms agree that an
            // eviction snaps the card back, rather than one of them relying on
            // a downstream side effect for it.
            snap_card_back_to_review(ctx, member, "trunk_queue_eviction", outcome).await;
        }
        TrunkEvictionCause::HeadConflict {
            evidence: reason,
            colliding_pr,
        } => {
            hand_eviction_to_conflict_lane(ctx, evidence, conflict_lane, member, &reason, colliding_pr, outcome).await;
        }
        TrunkEvictionCause::BaseBranchMismatch { pr_base } => {
            retire_eviction_with_no_remediation(ctx, member, &pr_base, outcome).await;
        }
    }
}

/// Terminate an eviction that no automated remediation can address: the PR is
/// not pointed at the branch this queue merges into, so there is no failing
/// build to fix and no conflict to resolve. Retire the intent (freeing the
/// dedup slot so the operator can retarget the PR and click Merge again) and
/// say exactly what is wrong.
///
/// Single-shot via `retire_trunk_merge_intent`'s own `status = 'active'`
/// guard, the same mechanism that keeps the cancellation snap-back single-shot.
async fn retire_eviction_with_no_remediation(
    ctx: &TrunkSweepContext<'_>,
    member: &ActiveTrunkMergeIntent,
    pr_base: &str,
    outcome: &mut TrunkSweepOutcome,
) {
    match ctx
        .work_db
        .retire_trunk_merge_intent(&member.intent.id, "base_branch_mismatch")
    {
        Ok(false) => return,
        Ok(true) => {}
        Err(err) => {
            tracing::warn!(
                intent_id = %member.intent.id,
                ?err,
                "trunk queue poller: failed to retire an eviction with no available remediation",
            );
            return;
        }
    }
    outcome.intents_retired += 1;
    outcome.merge_side_evictions += 1;
    tracing::warn!(
        work_item_id = %member.intent.work_item_id,
        pr_url = %member.intent.pr_url,
        pr_base,
        target_branch = %member.intent.target_branch,
        "trunk queue poller: eviction was a base-branch mismatch; no automated remediation exists",
    );
    snap_card_back_to_review(ctx, member, "trunk_queue_merge_failure", outcome).await;
    file_attention(
        ctx,
        &member.product_id,
        &member.intent.work_item_id,
        QueueAttention {
            kind: TRUNK_QUEUE_MERGE_FAILURE_ATTENTION_KIND,
            title: "Trunk could not merge this PR: it targets the wrong branch".to_owned(),
            body: format!(
                "{pr} was evicted from the Trunk merge queue **before any test ran**: its base branch \
                 is `{pr_base}`, but this queue merges into `{target}`.\n\n\
                 No rebase or code change fixes that, so Boss spawned no revision and consumed no CI \
                 attempt budget. Retarget the PR at `{target}` (`gh pr edit {pr} --base {target}`), \
                 then click Merge again to requeue it.",
                pr = member.intent.pr_url,
                target = member.intent.target_branch,
            ),
        },
        outcome,
    )
    .await;
}

/// Age-bounded backstop: tell a human when an intent has been out of the
/// queue in a terminal Trunk state for longer than
/// [`STALLED_RESUBMIT_ATTENTION_AFTER_SECS`] with nothing remediating it.
///
/// The three conditions are deliberately narrow, so a healthy remediation
/// cycle never trips this:
///
/// 1. The intent is `active` with a terminal `last_trunk_state` — the caller
///    already established this via [`already_resolved_terminal`].
/// 2. No `ci_remediations` row for the work item is `pending`/`running`. The
///    whole normal cycle (revision spawned → worker pushes → CI runs →
///    `on_ci_resolved` retires the attempt and writes the resubmit sentinel)
///    keeps such a row alive, so an in-flight fix suppresses this outright.
///    An attempt that reached a *terminal* status without the intent leaving
///    the terminal state is precisely the stranded shape.
/// 3. That state was recorded more than the threshold ago.
///
/// Filed through [`WorkDb::upsert_work_item_attention`], which folds onto
/// the existing open item of the same kind — so a stalled intent produces
/// one attention item, not one per 30-second sweep.
///
/// Best-effort throughout: a lookup failure declines to file rather than
/// filing on incomplete evidence, and an unparseable/absent
/// `last_trunk_state_at` likewise declines (an intent whose state timestamp
/// we cannot read has no measurable age; the next `record_trunk_merge_intent_state`
/// write repairs it). This never treats an unreadable value as healthy *or*
/// as stalled — it just doesn't answer.
async fn maybe_file_stalled_resubmit_attention(
    ctx: &TrunkSweepContext<'_>,
    member: &ActiveTrunkMergeIntent,
    outcome: &mut TrunkSweepOutcome,
) {
    let work_item_id = &member.intent.work_item_id;
    match ctx.work_db.active_ci_remediation_for_work_item(work_item_id) {
        // A fix is in flight — the normal path, and by far the common one.
        Ok(Some(_)) => return,
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                work_item_id,
                ?err,
                "trunk queue poller: could not check for an in-flight remediation; \
                 not filing a stalled-resubmit item on incomplete evidence",
            );
            return;
        }
    }
    let Some(state_at) = member
        .intent
        .last_trunk_state_at
        .as_deref()
        .and_then(|value| value.trim().parse::<i64>().ok())
    else {
        tracing::debug!(
            work_item_id,
            last_trunk_state_at = ?member.intent.last_trunk_state_at,
            "trunk queue poller: intent has no readable last_trunk_state_at; cannot age the stall",
        );
        return;
    };
    let age_secs = boss_engine_utils::epoch_time::now_epoch_secs().saturating_sub(state_at);
    if age_secs < STALLED_RESUBMIT_ATTENTION_AFTER_SECS {
        return;
    }

    let state = member.intent.last_trunk_state.as_deref().unwrap_or("failed");
    let hours = age_secs / 3600;
    let title = format!("PR has been out of the Trunk merge queue for {hours}h with nothing fixing it");
    let body = format!(
        "{pr} left the Trunk merge queue as `{state}` **{hours} hours ago**, and Boss has had no \
         in-flight CI remediation for it since. Nothing is going to resubmit it on its own.\n\n\
         Boss auto-resubmits an evicted PR once its CI-fix revision comes to rest and the PR's head \
         CI reads green. Reaching this state means that never happened — the revision was never \
         spawned, was withdrawn, or ended without pushing a commit — so the queue slot is simply \
         gone and the card is no longer moving.\n\n\
         What to check: whether the PR needs a fix pushed at all, and whether its CI-fix revision \
         (if one exists) got as far as a commit. Once the PR is genuinely ready, click Merge again \
         to resubmit it to the queue.",
        pr = member.intent.pr_url,
    );
    match ctx.work_db.upsert_work_item_attention(
        work_item_id,
        TRUNK_QUEUE_RESUBMIT_STALLED_ATTENTION_KIND,
        &title,
        &body,
    ) {
        Ok(_) => {
            outcome.attentions_filed += 1;
            tracing::warn!(
                work_item_id,
                pr_url = %member.intent.pr_url,
                state,
                age_secs,
                "trunk queue poller: intent stranded out of the queue with no remediation; operator told",
            );
        }
        Err(err) => tracing::warn!(
            work_item_id,
            ?err,
            "trunk queue poller: failed to file the stalled-resubmit attention item",
        ),
    }
}

/// Clear the Merging-lane columns so a card whose queue entry is definitively
/// gone stops rendering a stale "queued" badge. Shared by the two merge-side
/// eviction arms; `reason` is the `work_item_changed` change reason.
async fn snap_card_back_to_review(
    ctx: &TrunkSweepContext<'_>,
    member: &ActiveTrunkMergeIntent,
    reason: &str,
    outcome: &mut TrunkSweepOutcome,
) {
    match ctx
        .work_db
        .set_task_merge_queue_state(&member.intent.work_item_id, None, None)
    {
        Ok(true) => {
            outcome.state_writes += 1;
            ctx.publisher
                .publish_work_item_changed(&member.product_id, &member.intent.work_item_id, reason)
                .await;
        }
        Ok(false) => {}
        Err(err) => tracing::warn!(
            work_item_id = %member.intent.work_item_id,
            ?err,
            "trunk queue poller: failed to clear the merge-queue columns after a merge-side eviction",
        ),
    }
}

/// Persist the observed state on the intent, logging real transitions.
fn record_observed_state(ctx: &TrunkSweepContext<'_>, member: &ActiveTrunkMergeIntent, state: &str) {
    match ctx.work_db.record_trunk_merge_intent_state(&member.intent.id, state) {
        Ok(true) => tracing::info!(
            work_item_id = %member.intent.work_item_id,
            pr_url = %member.intent.pr_url,
            from = member.intent.last_trunk_state.as_deref().unwrap_or("-"),
            to = state,
            "trunk queue poller: trunk entry state changed",
        ),
        Ok(false) => {}
        Err(err) => tracing::warn!(
            intent_id = %member.intent.id,
            ?err,
            "trunk queue poller: failed to record trunk entry state",
        ),
    }
}

/// Retire an intent, optionally snapping its card back to Review.
///
/// `snap_back` clears the Merging-lane columns and files the "removed from
/// the queue" attention item; it is off for a merge, where the GitHub-side
/// merged observation owns the card's next move.
async fn retire_intent(
    ctx: &TrunkSweepContext<'_>,
    member: &ActiveTrunkMergeIntent,
    status: &str,
    snap_back: bool,
    outcome: &mut TrunkSweepOutcome,
) {
    match ctx.work_db.retire_trunk_merge_intent(&member.intent.id, status) {
        // `false` means another pass already retired it — the guard is what
        // keeps the snap-back and its attention item single-shot.
        Ok(false) => return,
        Ok(true) => {}
        Err(err) => {
            tracing::warn!(
                intent_id = %member.intent.id,
                ?err,
                "trunk queue poller: failed to retire merge intent",
            );
            return;
        }
    }
    outcome.intents_retired += 1;
    tracing::info!(
        work_item_id = %member.intent.work_item_id,
        pr_url = %member.intent.pr_url,
        status,
        "trunk queue poller: merge intent retired",
    );
    if !snap_back {
        return;
    }

    match ctx
        .work_db
        .set_task_merge_queue_state(&member.intent.work_item_id, None, None)
    {
        Ok(true) => {
            outcome.state_writes += 1;
            ctx.publisher
                .publish_work_item_changed(
                    &member.product_id,
                    &member.intent.work_item_id,
                    "trunk_queue_entry_cancelled",
                )
                .await;
        }
        Ok(false) => {}
        Err(err) => tracing::warn!(
            work_item_id = %member.intent.work_item_id,
            ?err,
            "trunk queue poller: failed to clear merge-queue columns after cancellation",
        ),
    }

    file_attention(
        ctx,
        &member.product_id,
        &member.intent.work_item_id,
        QueueAttention {
            kind: TRUNK_QUEUE_ENTRY_CANCELLED_ATTENTION_KIND,
            title: "PR was removed from the Trunk merge queue".to_owned(),
            body: format!(
                "{} left the Trunk merge queue as `cancelled` — a human ran `/trunk cancel`, the queue \
                 was drained, or Boss cancelled the entry.\n\n\
                 Cancellation is treated as a decision, not a failure: **no fix revision was spawned** \
                 and no CI attempt budget was consumed. The card is back in Review; click Merge again \
                 to resubmit it to the queue.",
                member.intent.pr_url
            ),
        },
        outcome,
    )
    .await;
}

/// Retire an intent whose task already reached a terminal status.
///
/// Deliberately synchronous and silent: the card has left the review
/// lifecycle, so there is nothing to publish or draw attention to — this
/// only stops the poller from chasing a moot entry forever and frees the
/// work item's dedup slot.
fn retire_moot_intent(ctx: &TrunkSweepContext<'_>, member: &ActiveTrunkMergeIntent, outcome: &mut TrunkSweepOutcome) {
    // `done` is overwhelmingly "the PR merged" (the merge poller's own
    // terminal path); `archived` is an operator retiring the card.
    let status = if member.task_status == "done" {
        "merged"
    } else {
        "cancelled"
    };
    match ctx.work_db.retire_trunk_merge_intent(&member.intent.id, status) {
        Ok(true) => {
            outcome.intents_retired += 1;
            tracing::info!(
                work_item_id = %member.intent.work_item_id,
                task_status = %member.task_status,
                status,
                "trunk queue poller: retired a merge intent whose task is already terminal",
            );
        }
        Ok(false) => {}
        Err(err) => tracing::warn!(
            intent_id = %member.intent.id,
            ?err,
            "trunk queue poller: failed to retire a moot merge intent",
        ),
    }
}

// ── Attention items ───────────────────────────────────────────────────────

/// The varying part of an attention item this module files.
struct QueueAttention {
    kind: &'static str,
    title: String,
    body: String,
}

/// File a queue-level attention item against the queue's anchor member —
/// the oldest waiting intent on it, else the oldest on a visible card (`list_active_trunk_merge_intents`
/// orders by `created_at`, so the anchor is stable across sweeps).
/// Attention items must attach to a work item or an execution, and a queue
/// is neither.
async fn file_queue_attention(
    ctx: &TrunkSweepContext<'_>,
    members: &[ActiveTrunkMergeIntent],
    attention: QueueAttention,
    outcome: &mut TrunkSweepOutcome,
) {
    let anchor = members
        .iter()
        .find(|member| is_waiting_member(member))
        .or_else(|| members.iter().find(|member| is_visible_card(member)))
        .or_else(|| members.first());
    let Some(anchor) = anchor else {
        return;
    };
    file_attention(ctx, &anchor.product_id, &anchor.intent.work_item_id, attention, outcome).await;
}

async fn file_attention(
    ctx: &TrunkSweepContext<'_>,
    product_id: &str,
    work_item_id: &str,
    attention: QueueAttention,
    outcome: &mut TrunkSweepOutcome,
) {
    match ctx.work_db.create_attention_item(CreateAttentionItemInput {
        execution_id: None,
        work_item_id: Some(work_item_id.to_owned()),
        kind: attention.kind.to_owned(),
        status: None,
        title: attention.title,
        body_markdown: attention.body,
        resolved_at: None,
    }) {
        Ok(item) => {
            outcome.attentions_filed += 1;
            ctx.publisher
                .publish_frontend_event_on_product(product_id, FrontendEvent::AttentionItemCreated { item })
                .await;
        }
        Err(err) => tracing::warn!(
            work_item_id,
            kind = attention.kind,
            ?err,
            "trunk queue poller: failed to file attention item",
        ),
    }
}

mod conflict_handoff;
use conflict_handoff::hand_eviction_to_conflict_lane;

#[cfg(test)]
mod tests;
