//! Which PRs a detection pass probes in full, which it probes only to learn
//! whether they merged or closed, and how often.
//!
//! A full probe (CI rollup, reviews, mergeability) is the expensive query
//! and is only worth its cost for a PR the poller will *act on*. Everything
//! else is tracked solely so a merge or a close is still recorded, and a
//! shallow probe (see [`crate::probe::PR_SHALLOW_FIELDS`]) answers that for a
//! tenth of the work, for many PRs per query, on a slower cadence.
//!
//! | Tier    | Rows                                                                                         | Cadence       |
//! | ------- | -------------------------------------------------------------------------------------------- | ------------- |
//! | full    | blocked rows (merge conflict, CI failure, dependency / review feedback, stranded)            | every pass    |
//! |         | `in_review` rows in an active product, not parked, not dormant                               | every pass    |
//! |         | `in_review` rows with a merge in flight (a recorded merge request, durable queue state, or last seen queued), including parked rows | every pass    |
//! | shallow | parked rows without a merge in flight, rows in other products, rows GitHub has not touched for [`DORMANT_AFTER_SECS`] | every [`SHALLOW_PROBE_INTERVAL`] |
//! |         | rows held `active` for a review, and revisions in review under a root that is terminal or deleted | every [`SHALLOW_PROBE_INTERVAL`] |
//!
//! Merge and close detection covers every tracked PR in every product; only
//! how often a PR is asked about, and how much, depends on the tier. Nothing
//! here remembers that a PR was "not merged": a shallow row that is not due is
//! simply not asked about this pass, and a due row is always asked afresh.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use tokio::time::Instant;

use super::*;
use crate::probe::ProbeDepth;
use boss_observation_contracts::ci_observations::MAX_CI_INTERVAL;

/// How long a PR watched only for merge or close goes between probes.
pub(crate) const SHALLOW_PROBE_INTERVAL: Duration = Duration::from_secs(5 * 60);

/// Initial and maximum backoff for deterministic / inaccessible per-URL errors
/// (`FORBIDDEN`, SAML, repository `NOT_FOUND`, malformed query, invalid URL).
pub(crate) const PERMANENT_FAILURE_BASE_SECS: u64 = 5 * 60;
pub(crate) const PERMANENT_FAILURE_MAX_SECS: u64 = 60 * 60;

/// Initial and maximum backoff after repeated transient per-URL probe errors
/// (after the 1-failure grace pass on the full tier so single blips add 0 ms
/// detection latency).
pub(crate) const TRANSIENT_FAILURE_BASE_SECS: u64 = 2 * 60;
pub(crate) const TRANSIENT_FAILURE_MAX_SECS: u64 = 15 * 60;

/// How rarely an idle `in_review` PR with no merge in flight and unchanged
/// `(head_ref_oid, updated_at)` re-queries merge-queue timeline events as a
/// backstop (any `updatedAt` / `headRefOid` change or merge request checks
/// immediately on the current pass).
pub(crate) const IDLE_UNCHANGED_DEQUEUE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// How rarely a non-retiring already-merged PR (for example one refused on a
/// non-default base branch) is rechecked in the shallow tier.
pub(crate) const TERMINAL_MERGED_RECHECK_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// A PR GitHub last updated at least this long ago is dormant: nobody has
/// pushed, commented, reviewed or labelled it for two weeks, so it is watched
/// like a parked one until something touches it. The shallow probe reads
/// `updatedAt`, so activity returns the PR to the full tier on the next pass.
pub(crate) const DORMANT_AFTER_SECS: i64 = 14 * 24 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObservedTerminal {
    Merged,
    ClosedUnmerged,
}

/// What the poller remembers about one PR between passes.
#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
struct UrlMemory {
    /// When the poller first tracked the URL, the age of one never observed.
    first_seen: Instant,
    /// When any probe last answered for it.
    last_observed: Option<Instant>,
    /// GitHub's `updatedAt` at the last probe that reported one.
    updated_at: Option<String>,
    /// The last full probe saw the PR in a merge queue or with auto-merge armed.
    #[builder(default)]
    queued: bool,
    /// Consecutive non-budget/non-rate-limit probe errors for this URL.
    #[builder(default)]
    consecutive_failures: u32,
    /// Earliest instant to probe this URL again after repeated or permanent errors.
    backoff_until: Option<Instant>,
    /// Whether the active backoff came from a permanent/inaccessible error
    /// rather than a transient error. Transient backoff is bypassed and cleared
    /// as soon as a merge is in flight or the PR is queued.
    #[builder(default)]
    backoff_permanent: bool,
    /// Last terminal lifecycle verdict observed for a row that stayed tracked.
    terminal_state: Option<ObservedTerminal>,
    /// The sweep has confirmed this terminal row is staying tracked on purpose
    /// (refused non-default base, or a human-driven closed-unmerged card). A
    /// merged/closed observation whose retirement merely failed must not set
    /// this, so the next pass still probes in full.
    #[builder(default)]
    non_retiring: bool,
    /// Last `(head_ref_oid, updated_at, checked_at)` covered by a clean dequeue query.
    last_dequeue_check: Option<(Option<String>, Option<String>, Instant)>,
}

/// Per-PR memory the tier decision reads, kept across passes in
/// [`crate::PassState`].
///
/// It holds facts about *when and what was observed*, never a conclusion
/// that a PR is still unmerged: every shallow probe asks GitHub afresh.
#[derive(Debug, Default)]
pub(crate) struct ProbeMemory {
    by_url: HashMap<String, UrlMemory>,
}

impl ProbeMemory {
    /// Track exactly `live`: new URLs start unobserved, URLs no longer
    /// tracked are forgotten, so the memory stays the size of the candidate set.
    pub(crate) fn track(&mut self, live: &HashSet<&str>, now: Instant) {
        self.by_url.retain(|url, _| live.contains(url.as_str()));
        for url in live {
            self.by_url
                .entry((*url).to_owned())
                .or_insert_with(|| UrlMemory::builder().first_seen(now).build());
        }
    }

    /// Record a successful full probe.
    pub(crate) fn observe_full(&mut self, url: &str, probe: &PrLifecycleProbe, now: Instant) {
        let Some(entry) = self.by_url.get_mut(url) else { return };
        entry.last_observed = Some(now);
        entry.consecutive_failures = 0;
        entry.backoff_until = None;
        entry.backoff_permanent = false;
        if let Some(updated_at) = &probe.updated_at {
            entry.updated_at = Some(updated_at.clone());
        }
        entry.queued =
            matches!(probe.state, PrLifecycleState::Open(_)) && (probe.in_merge_queue || probe.auto_merge_enabled);
        entry.terminal_state = match &probe.state {
            PrLifecycleState::Merged => Some(ObservedTerminal::Merged),
            PrLifecycleState::ClosedUnmerged => Some(ObservedTerminal::ClosedUnmerged),
            PrLifecycleState::Open(_) => None,
        };
        if matches!(probe.state, PrLifecycleState::Open(_)) {
            entry.non_retiring = false;
        } else if matches!(probe.state, PrLifecycleState::Merged) && probe.base_branch_error.is_some() {
            entry.non_retiring = true;
        }
    }

    /// Record a successful shallow probe, including whether it saw the PR
    /// queued or with auto-merge armed so the next pass can promote it.
    #[cfg(test)]
    pub(crate) fn observe_shallow(&mut self, url: &str, updated_at: Option<&str>, queued: bool, now: Instant) {
        self.observe_shallow_with_terminal(url, updated_at, queued, None, now);
    }

    pub(crate) fn observe_shallow_with_terminal(
        &mut self,
        url: &str,
        updated_at: Option<&str>,
        queued: bool,
        terminal: Option<ObservedTerminal>,
        now: Instant,
    ) {
        let Some(entry) = self.by_url.get_mut(url) else { return };
        entry.last_observed = Some(now);
        entry.consecutive_failures = 0;
        entry.backoff_until = None;
        entry.backoff_permanent = false;
        if let Some(updated_at) = updated_at {
            entry.updated_at = Some(updated_at.to_owned());
        }
        entry.queued = queued && terminal.is_none();
        entry.terminal_state = terminal;
        if terminal.is_none() {
            entry.non_retiring = false;
        }
    }

    /// Record a failed probe for `url`. Rate-limit rejections, request-level
    /// auth/query rejections and pass-deadline deferrals are pass-level
    /// failures and do not penalize the URL.
    /// Deterministic / inaccessible errors scoped to a PR or repository back
    /// off immediately (`5m -> 60m`); transient errors leave a 1-failure grace
    /// pass on `Full` (2 on `Shallow`, and never back off active merges in
    /// flight) before backing off. A URL with a live CI interest never backs
    /// off beyond `MAX_CI_INTERVAL`, so a recovered GitHub cannot hold its
    /// publication for the ordinary 15-minute transient maximum.
    pub(crate) fn observe_error(
        &mut self,
        url: &str,
        err: &str,
        depth: ProbeDepth,
        merge_in_flight: bool,
        ci_interest: bool,
        now: Instant,
    ) {
        if !crate::error_backoff_enabled() {
            return;
        }
        if crate::poll_metrics::is_rate_limit_error(err)
            || crate::probe_budget::is_deadline_error(err)
            || crate::probe::is_pass_level_probe_error(err)
        {
            return;
        }
        let Some(entry) = self.by_url.get_mut(url) else { return };
        let permanent = crate::probe::is_inaccessible_probe_error(err) || err.contains("not a canonical GitHub PR URL");
        if permanent {
            entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
            let delay = boss_backoff::exponential_delay(
                Duration::from_secs(PERMANENT_FAILURE_BASE_SECS),
                Duration::from_secs(PERMANENT_FAILURE_MAX_SECS),
                entry.consecutive_failures.saturating_sub(1),
            );
            entry.backoff_until = Some(now + delay);
            entry.backoff_permanent = true;
            return;
        }
        if merge_in_flight {
            if !entry.backoff_permanent {
                entry.backoff_until = None;
                entry.consecutive_failures = 0;
            }
            return;
        }
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let grace = match depth {
            ProbeDepth::Full => 1,
            ProbeDepth::Shallow => 2,
        };
        if entry.consecutive_failures > grace {
            let max = if ci_interest {
                MAX_CI_INTERVAL
            } else {
                Duration::from_secs(TRANSIENT_FAILURE_MAX_SECS)
            };
            let base = match depth {
                ProbeDepth::Full => Duration::from_secs(TRANSIENT_FAILURE_BASE_SECS),
                ProbeDepth::Shallow => SHALLOW_PROBE_INTERVAL,
            }
            .min(max);
            let delay = boss_backoff::exponential_delay(base, max, entry.consecutive_failures - grace - 1);
            entry.backoff_until = Some(now + delay);
            entry.backoff_permanent = false;
        }
    }

    /// Ensure `url` has a memory entry so adaptive/shared-CI probes can record
    /// observations and backoffs even before the next full sweep tracks it.
    pub(crate) fn ensure_tracked(&mut self, url: &str, now: Instant) {
        self.by_url
            .entry(url.to_owned())
            .or_insert_with(|| UrlMemory::builder().first_seen(now).build());
    }

    pub(crate) fn is_backed_off(&self, url: &str, now: Instant) -> bool {
        self.is_backed_off_for(url, false, now)
    }

    /// Whether `url` is currently backed off. When `merge_in_flight` is true,
    /// transient backoff earned while idle is bypassed so active merges and
    /// queued PRs are never delayed.
    pub(crate) fn is_backed_off_for(&self, url: &str, merge_in_flight: bool, now: Instant) -> bool {
        if !crate::error_backoff_enabled() {
            return false;
        }
        self.by_url.get(url).is_some_and(|entry| {
            entry.backoff_until.is_some_and(|until| now < until) && (!merge_in_flight || entry.backoff_permanent)
        })
    }

    /// Record that `url` is staying tracked on purpose after a terminal
    /// observation (refused unlanded base, or a human-driven closed card).
    pub(crate) fn mark_non_retiring(&mut self, url: &str) {
        if let Some(entry) = self.by_url.get_mut(url) {
            entry.non_retiring = true;
        }
    }

    pub(crate) fn is_non_retiring(&self, url: &str) -> bool {
        self.by_url.get(url).is_some_and(|entry| entry.non_retiring)
    }

    /// Clear transient backoff for `url` (e.g. when a merge is requested or the
    /// PR is queued), leaving permanent/inaccessible backoff intact.
    pub(crate) fn clear_transient_backoff(&mut self, url: &str) {
        if let Some(entry) = self.by_url.get_mut(url)
            && !entry.backoff_permanent
        {
            entry.backoff_until = None;
            entry.consecutive_failures = 0;
        }
    }

    pub(crate) fn terminal_state(&self, url: &str) -> Option<ObservedTerminal> {
        self.by_url.get(url).and_then(|entry| entry.terminal_state)
    }

    /// Whether an idle `in_review` PR with no merge in flight needs a dequeue
    /// timeline query this pass. Probes without `updatedAt` (test stubs) always
    /// check; unchanged `(head_oid, updated_at)` re-checks at most every
    /// [`IDLE_UNCHANGED_DEQUEUE_INTERVAL`] (15 minutes).
    pub(crate) fn should_check_dequeue(
        &self,
        url: &str,
        head_oid: Option<&str>,
        updated_at: Option<&str>,
        now: Instant,
    ) -> bool {
        if !crate::error_backoff_enabled() {
            return true;
        }
        let Some(updated_at) = updated_at else {
            return true;
        };
        let Some(entry) = self.by_url.get(url) else {
            return true;
        };
        let Some((last_head, last_updated, checked_at)) = &entry.last_dequeue_check else {
            return true;
        };
        !(last_head.as_deref() == head_oid
            && last_updated.as_deref() == Some(updated_at)
            && now.saturating_duration_since(*checked_at) < IDLE_UNCHANGED_DEQUEUE_INTERVAL)
    }

    pub(crate) fn record_dequeue_checked(
        &mut self,
        url: &str,
        head_oid: Option<&str>,
        updated_at: Option<&str>,
        now: Instant,
    ) {
        let Some(entry) = self.by_url.get_mut(url) else { return };
        entry.last_dequeue_check = Some((head_oid.map(str::to_owned), updated_at.map(str::to_owned), now));
    }

    /// GitHub has not touched the PR for [`DORMANT_AFTER_SECS`], as of the
    /// last probe that reported when. A PR never probed, or whose probe gave no
    /// `updatedAt`, is not dormant: unknown is treated as active.
    pub(crate) fn is_dormant(&self, url: &str, epoch_now: i64) -> bool {
        self.by_url
            .get(url)
            .and_then(|entry| entry.updated_at.as_deref())
            .and_then(boss_engine_utils::iso8601::parse_iso8601_lenient)
            .is_some_and(|updated| epoch_now.saturating_sub(updated) >= DORMANT_AFTER_SECS)
    }

    /// The last probe saw the PR queued or with auto-merge armed.
    pub(crate) fn is_queued(&self, url: &str) -> bool {
        self.by_url.get(url).is_some_and(|entry| entry.queued)
    }

    /// A shallow probe of the PR is due: it has never been observed, or was
    /// last observed [`SHALLOW_PROBE_INTERVAL`] ago or more. Any observation
    /// counts, a full one included: a PR that has just left the full tier was
    /// seen a moment ago.
    pub(crate) fn shallow_due(&self, url: &str, now: Instant) -> bool {
        if self.is_backed_off(url, now) {
            return false;
        }
        let interval = if crate::error_backoff_enabled()
            && self.is_non_retiring(url)
            && matches!(self.terminal_state(url), Some(ObservedTerminal::Merged))
        {
            TERMINAL_MERGED_RECHECK_INTERVAL
        } else {
            SHALLOW_PROBE_INTERVAL
        };
        match self.by_url.get(url).and_then(|entry| entry.last_observed) {
            Some(observed) => now.saturating_duration_since(observed) >= interval,
            None => true,
        }
    }

    /// How long the PR has gone without any probe answering for it, counted
    /// from when it was first tracked if it never has.
    pub(crate) fn unobserved_for(&self, url: &str, now: Instant) -> Duration {
        self.by_url.get(url).map_or(Duration::ZERO, |entry| {
            now.saturating_duration_since(entry.last_observed.unwrap_or(entry.first_seen))
        })
    }
}

/// What the probe tiers remember between passes, kept in [`crate::PassState`].
#[derive(Debug, Default)]
pub(crate) struct TierState {
    /// When each tracked PR was last observed, and what it showed.
    pub(crate) memory: ProbeMemory,
    /// The active products: the product selected in the app plus any named
    /// by dispatch focus. Set by the loop before each pass. `None` singles
    /// out no product, so every product is active.
    pub(crate) active_products: Option<HashSet<String>>,
    /// Unix epoch used to decide whether a PR is dormant. Tests pin this so a
    /// fixture `updatedAt` cannot age out against the wall clock. `None` reads
    /// [`boss_engine_utils::epoch_time::now_epoch_secs`] at plan time.
    pub(crate) epoch_now: Option<i64>,
}

/// Why a PR is in the tier it is in. Counted into the per-pass log line so a
/// surprising tier is explainable without reading the code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TierReason {
    /// Blocked on a conflict, a CI failure or another reason that keeps a PR
    /// on the poller's lists, or stranded without a signal.
    Blocked,
    /// `in_review` in an active product.
    ActiveProduct,
    /// A merge is in flight for the row.
    MergeInFlight,
    /// Parked: kept only to record that the PR merged or closed.
    Parked,
    /// `in_review` in a product that is not active.
    OtherProduct,
    /// Not updated on GitHub for [`DORMANT_AFTER_SECS`].
    Dormant,
    /// Not an `in_review` or blocked row at all: a row held `active` for a
    /// review, or revisions in review whose root is terminal or deleted. No
    /// open-PR upkeep exists for these, so they are never probed in full on
    /// their own account.
    TerminalWatch,
}

impl TierReason {
    fn is_full(self) -> bool {
        matches!(self, Self::Blocked | Self::ActiveProduct | Self::MergeInFlight)
    }
}

/// What a pass knows about its candidates when it chooses tiers.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct TierInputs<'a> {
    /// PR urls of rows that are always probed in full.
    pub(crate) always_full: Vec<&'a str>,
    /// The `in_review` rows.
    pub(crate) in_review: &'a [PendingMergeCheck],
    /// Work item ids of parked rows among `in_review`.
    pub(crate) parked: &'a HashSet<String>,
    /// Work item ids with a merge in flight; `None` when that could not be
    /// read, which counts every row as having one rather than guess.
    pub(crate) merge_in_flight: Option<&'a HashSet<String>>,
    /// The active products: the product selected in the app plus any named
    /// by dispatch focus. `None` when no product is singled out, which makes
    /// every product active.
    pub(crate) active_products: Option<&'a HashSet<String>>,
    /// PR urls watched only for merge or close, one per watching row or
    /// chain (see [`TierReason::TerminalWatch`]).
    #[builder(default)]
    pub(crate) terminal_watch: Vec<&'a str>,
    /// Blocked, stranded, and awaiting-CI rows that can carry a merge in
    /// flight. [`compute_merging_urls`] unions these with [`Self::in_review`]
    /// so a blocked row with a pending merge is never treated as idle.
    #[builder(default)]
    pub(crate) extra_merge_candidates: Vec<&'a PendingMergeCheck>,
}

/// The tiers one pass probes.
#[derive(Debug, Default)]
pub(crate) struct TierPlan {
    /// PR urls probed in full this pass.
    pub(crate) full: Vec<String>,
    /// Every PR url watched only for merge or close.
    pub(crate) shallow: Vec<String>,
    /// The part of [`Self::shallow`] due for a probe this pass.
    pub(crate) shallow_due: Vec<String>,
    /// Full-tier PR urls withheld from probing this pass due to error backoff.
    pub(crate) backed_off: Vec<String>,
    /// Row counts by [`TierReason`].
    pub(crate) reasons: HashMap<&'static str, usize>,
}

impl TierReason {
    /// The name a [`TierPlan::reasons`] count is filed under.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::ActiveProduct => "active_product",
            Self::MergeInFlight => "merge_in_flight",
            Self::Parked => "parked",
            Self::OtherProduct => "other_product",
            Self::Dormant => "dormant",
            Self::TerminalWatch => "terminal_watch",
        }
    }
}

fn in_review_tier(
    row: &PendingMergeCheck,
    inputs: &TierInputs<'_>,
    memory: &ProbeMemory,
    epoch_now: i64,
) -> TierReason {
    // A merge in flight is detected on every pass even while the row is
    // parked: the parked skip in `sweep_one` still withholds open-PR upkeep.
    let merging =
        inputs.merge_in_flight.is_none_or(|ids| ids.contains(&row.work_item_id)) || memory.is_queued(&row.pr_url);
    if merging {
        return TierReason::MergeInFlight;
    }
    if inputs.parked.contains(&row.work_item_id) {
        return TierReason::Parked;
    }
    if inputs
        .active_products
        .is_some_and(|active| !active.contains(&row.product_id))
    {
        return TierReason::OtherProduct;
    }
    if memory.is_dormant(&row.pr_url, epoch_now) {
        return TierReason::Dormant;
    }
    TierReason::ActiveProduct
}

fn row_is_merging(
    row: &PendingMergeCheck,
    merge_in_flight: Option<&HashSet<String>>,
    memory: Option<&ProbeMemory>,
) -> bool {
    merge_in_flight.is_none_or(|ids| ids.contains(&row.work_item_id))
        || memory.is_some_and(|memory| memory.is_queued(&row.pr_url))
}

/// PR URLs currently considered merging (merge request in flight, unreadable
/// merge-in-flight set, or last observed queued / auto-merge armed).
/// Shared by [`plan_tiers`], [`probe_by_tier`], reconcile, and adaptive CI
/// demotion so every path agrees, including blocked and stranded rows.
pub(crate) fn compute_merging_urls<'a>(inputs: &'a TierInputs<'a>, memory: &ProbeMemory) -> HashSet<&'a str> {
    let mut merging_urls: HashSet<&'a str> = HashSet::new();
    for row in inputs
        .in_review
        .iter()
        .chain(inputs.extra_merge_candidates.iter().copied())
    {
        if row_is_merging(row, inputs.merge_in_flight, Some(memory)) {
            merging_urls.insert(row.pr_url.as_str());
        }
    }
    merging_urls
}

/// Owned form of [`compute_merging_urls`] for reconcile and adaptive polling.
/// An unreadable `merge_in_flight` set (`None`) counts every candidate as
/// merging rather than guessing none are.
pub(crate) fn merging_pr_urls<'a>(
    candidates: impl IntoIterator<Item = &'a PendingMergeCheck>,
    merge_in_flight: Option<&HashSet<String>>,
    memory: Option<&ProbeMemory>,
) -> HashSet<String> {
    candidates
        .into_iter()
        .filter(|row| row_is_merging(row, merge_in_flight, memory))
        .map(|row| row.pr_url.clone())
        .collect()
}

/// [`merging_pr_urls`] for the targeted reconcile path, which must also
/// honour queue memory for URLs outside the candidate lists (held-active,
/// orphaned-chain and subscription-only entries). An unreadable merge-in-flight
/// set conservatively treats every requested URL as merging.
pub(crate) fn merging_pr_urls_for_reconcile(
    candidate_lists: &[&[PendingMergeCheck]],
    probe_urls: &[String],
    merge_in_flight: Option<&HashSet<String>>,
    memory: Option<&ProbeMemory>,
) -> HashSet<String> {
    let mut merging = merging_pr_urls(
        candidate_lists.iter().flat_map(|rows| rows.iter()),
        merge_in_flight,
        memory,
    );
    if let Some(memory) = memory {
        merging.extend(probe_urls.iter().filter(|url| memory.is_queued(url)).cloned());
    }
    if merge_in_flight.is_none() {
        merging.extend(probe_urls.iter().cloned());
    }
    merging
}

/// After a pass has tried to retire terminal rows, mark those that are still
/// tracked on purpose so the next pass can demote them. A merged/closed row
/// whose retirement merely failed is left unmarked and stays on the full tier.
pub(crate) fn record_intentionally_non_retiring<'a>(
    work_db: &WorkDb,
    memory: &mut ProbeMemory,
    candidates: impl IntoIterator<Item = &'a PendingMergeCheck>,
    results: &HashMap<String, std::result::Result<PrLifecycleProbe, String>>,
) {
    if !crate::error_backoff_enabled() {
        return;
    }
    for candidate in candidates {
        let Some(Ok(probe)) = results.get(&candidate.pr_url) else {
            continue;
        };
        if matches!(probe.state, PrLifecycleState::Open(_)) {
            continue;
        }
        if matches!(probe.state, PrLifecycleState::Merged) && probe.base_branch_error.is_some() {
            // A merge into a non-default branch is intentionally retained:
            // `complete_merged_transition` refuses it until a human lands
            // the work in the default branch.
            memory.mark_non_retiring(&candidate.pr_url);
            continue;
        }
        if matches!(probe.state, PrLifecycleState::ClosedUnmerged) {
            // A closed-unmerged row is retained only when the close path
            // deliberately skips it. A non-human row whose retirement merely
            // failed must stay on the full tier and be retried next pass.
            let human_driven = match work_db.get_work_item(&candidate.work_item_id) {
                Ok(crate::work::WorkItem::Task(task) | crate::work::WorkItem::Chore(task)) => task.human_driven,
                _ => false,
            };
            if human_driven {
                memory.mark_non_retiring(&candidate.pr_url);
            }
        }
    }
}

/// Choose the tier of every tracked PR. A PR any of whose rows needs the full
/// probe is probed in full; otherwise it is shallow, and due when it has not
/// been observed for [`SHALLOW_PROBE_INTERVAL`].
pub(crate) fn plan_tiers<'a>(
    inputs: &'a TierInputs<'a>,
    memory: &ProbeMemory,
    now: Instant,
    epoch_now: i64,
) -> TierPlan {
    let mut plan = TierPlan::default();
    let mut full_seen: HashSet<&'a str> = HashSet::new();
    let mut backed_off_seen: HashSet<&'a str> = HashSet::new();
    let mut shallow_candidates: Vec<&'a str> = Vec::new();
    let merging_urls = compute_merging_urls(inputs, memory);
    for url in &inputs.always_full {
        *plan.reasons.entry(TierReason::Blocked.key()).or_default() += 1;
        let url = *url;
        let merging = merging_urls.contains(url);
        if crate::error_backoff_enabled()
            && memory.is_non_retiring(url)
            && memory.terminal_state(url).is_some()
            && !merging
        {
            shallow_candidates.push(url);
        } else if memory.is_backed_off_for(url, merging, now) {
            if backed_off_seen.insert(url) {
                plan.backed_off.push(url.to_owned());
            }
        } else if full_seen.insert(url) {
            plan.full.push(url.to_owned());
        }
    }
    for row in inputs.in_review {
        let reason = in_review_tier(row, inputs, memory, epoch_now);
        *plan.reasons.entry(reason.key()).or_default() += 1;
        let url = row.pr_url.as_str();
        let merging = merging_urls.contains(url);
        if reason.is_full() {
            if crate::error_backoff_enabled()
                && memory.is_non_retiring(url)
                && memory.terminal_state(url).is_some()
                && !merging
            {
                shallow_candidates.push(url);
            } else if memory.is_backed_off_for(url, merging, now) {
                if backed_off_seen.insert(url) {
                    plan.backed_off.push(url.to_owned());
                }
            } else if full_seen.insert(url) {
                plan.full.push(url.to_owned());
            }
        } else {
            shallow_candidates.push(url);
        }
    }
    for url in &inputs.terminal_watch {
        *plan.reasons.entry(TierReason::TerminalWatch.key()).or_default() += 1;
        shallow_candidates.push(url);
    }
    let mut shallow_seen: HashSet<&str> = HashSet::new();
    for url in shallow_candidates {
        if full_seen.contains(url) || backed_off_seen.contains(url) || !shallow_seen.insert(url) {
            continue;
        }
        plan.shallow.push(url.to_owned());
        if memory.shallow_due(url, now) {
            plan.shallow_due.push(url.to_owned());
        }
    }
    plan
}

/// What one pass's probes did, for the per-pass log line.
#[derive(bon::Builder)]
pub(crate) struct TierOutcome<'a> {
    pub(crate) plan: &'a TierPlan,
    pub(crate) full_observed: usize,
    pub(crate) shallow_observed: usize,
    pub(crate) full_chunks: crate::ProbeWork,
    pub(crate) shallow_chunks: crate::ProbeWork,
    pub(crate) active_products: Option<&'a HashSet<String>>,
}

/// Log how the pass spent its probes, per tier. One line a pass, at `info`:
/// starvation of the slow tier is a matter of a number growing across lines,
/// and it must be visible without raising the log level.
pub(crate) fn log_tier_outcome(outcome: &TierOutcome<'_>, memory: &ProbeMemory, now: Instant) {
    let oldest = |urls: &[String]| {
        urls.iter()
            .map(|url| memory.unobserved_for(url, now))
            .max()
            .unwrap_or_default()
    };
    let chunk = |work: &crate::ProbeWork| {
        // `deferred` counts every chunk not completed; split it into the ones
        // that were sent and failed, and the ones never sent.
        let failed = work.attempted.saturating_sub(work.completed);
        let not_sent = work.deferred.saturating_sub(failed);
        (work.attempted, failed, not_sent)
    };
    let (full_attempted, full_failed, full_deferred) = chunk(&outcome.full_chunks);
    let (shallow_attempted, shallow_failed, shallow_deferred) = chunk(&outcome.shallow_chunks);
    let count = |reason: TierReason| outcome.plan.reasons.get(reason.key()).copied().unwrap_or(0);
    tracing::info!(
        full_prs = outcome.plan.full.len(),
        full_observed = outcome.full_observed,
        full_chunks_attempted = full_attempted,
        full_chunks_failed = full_failed,
        full_chunks_deferred = full_deferred,
        full_oldest_unobserved_secs = oldest(&outcome.plan.full).as_secs(),
        shallow_prs = outcome.plan.shallow.len(),
        shallow_due = outcome.plan.shallow_due.len(),
        shallow_observed = outcome.shallow_observed,
        shallow_chunks_attempted = shallow_attempted,
        shallow_chunks_failed = shallow_failed,
        shallow_chunks_deferred = shallow_deferred,
        shallow_oldest_unobserved_secs = oldest(&outcome.plan.shallow).as_secs(),
        rows_blocked = count(TierReason::Blocked),
        rows_active_product = count(TierReason::ActiveProduct),
        rows_merge_in_flight = count(TierReason::MergeInFlight),
        rows_parked = count(TierReason::Parked),
        rows_other_product = count(TierReason::OtherProduct),
        rows_dormant = count(TierReason::Dormant),
        rows_terminal_watch = count(TierReason::TerminalWatch),
        active_products = outcome.active_products.map_or(0, HashSet::len),
        every_product_active = outcome.active_products.is_none(),
        "merge poller: probe tiers",
    );
}

/// One pass's probe request: every tracked PR and what the pass knows about
/// the rows behind them.
pub(crate) struct TierRequest<'a> {
    pub(crate) work_db: &'a WorkDb,
    pub(crate) state: &'a crate::PassState,
    pub(crate) inputs: TierInputs<'a>,
    /// Every tracked PR url, deduplicated.
    pub(crate) all_urls: &'a [String],
}

/// What [`probe_by_tier`] hands back to the pass.
pub(crate) struct TieredProbe {
    /// What the walks read: every full probe result, plus the shallow
    /// probes that found their PR merged or closed.
    pub(crate) results: HashMap<String, std::result::Result<PrLifecycleProbe, String>>,
    /// Draft state observed for open shallow-tier PRs, so changes made on
    /// GitHub are recorded without promoting those PRs to full probes.
    pub(crate) shallow_draft_states: HashMap<String, bool>,
    /// Shallow-tier PRs the walks have nothing to do for: still open, not due
    /// this pass, or not answered. A shallow probe says nothing about an open
    /// PR beyond that it is open, so no open-PR upkeep may run from it.
    pub(crate) unwalked: HashSet<String>,
    /// Review-guide source observation sequences, allocated ahead of the full
    /// probe (see [`crate::pass::allocate_source_observation_sequences`]).
    pub(crate) sequences: HashMap<String, i64>,
    /// When the oldest contributing chunk started. The snapshot ages from
    /// this instant, not from when the last chunk finished.
    pub(crate) taken_at: Instant,
}

/// Probe every tracked PR at the depth its tier calls for: the full tier
/// first, then the shallow PRs that are due, so the PRs the poller acts on are
/// never queued behind the ones it only watches.
pub(crate) async fn probe_by_tier(probe: &dyn MergeProbe, request: TierRequest<'_>) -> TieredProbe {
    let TierRequest {
        work_db,
        state,
        inputs,
        all_urls,
    } = request;
    let (mut plan, merging_urls) = {
        let mut tiering = state.tiering();
        let now = Instant::now();
        tiering
            .memory
            .track(&all_urls.iter().map(String::as_str).collect(), now);
        let merging_urls: HashSet<String> = compute_merging_urls(&inputs, &tiering.memory)
            .into_iter()
            .map(str::to_owned)
            .collect();
        for url in &merging_urls {
            tiering.memory.clear_transient_backoff(url);
        }
        let plan = plan_tiers(
            &inputs,
            &tiering.memory,
            now,
            tiering
                .epoch_now
                .unwrap_or_else(boss_engine_utils::epoch_time::now_epoch_secs),
        );
        (plan, merging_urls)
    };
    // Due worker interests need the full rollup even for held, dormant,
    // parked, or not-yet-bound PRs. A non-due interest stays on the
    // shallow tier so ordinary lifecycle watching is not skipped.
    {
        let now = Instant::now();
        let tiering = state.tiering();
        let due_interests: HashSet<String> = crate::shared_ci::due_urls(probe).into_iter().collect();
        for url in crate::shared_ci::interested_urls(probe) {
            if !due_interests.contains(&url) || tiering.memory.is_backed_off_for(&url, merging_urls.contains(&url), now)
            {
                continue;
            }
            plan.shallow.retain(|candidate| candidate != &url);
            plan.shallow_due.retain(|candidate| candidate != &url);
            if !plan.full.contains(&url) {
                plan.full.push(url);
            }
        }
    }
    let sequences = crate::pass::allocate_source_observation_sequences(work_db, &plan.full);
    state.probe_order.lock().unwrap().observation.clear();
    let trace = &state.trace;
    let full_chunks_before = trace.probe_work(ProbeDepth::Full.chunk_work_kind());
    let shallow_chunks_before = trace.probe_work(ProbeDepth::Shallow.chunk_work_kind());
    let mut results = crate::shared_ci::probe_full_batch(probe, &plan.full).await;
    let shallow_results = if plan.shallow_due.is_empty() {
        HashMap::new()
    } else {
        probe.probe_shallow_batch(&plan.shallow_due).await
    };
    let observation = state.probe_order.lock().unwrap().observation.clone();

    let mut shallow_observed = 0;
    let mut shallow_draft_states = HashMap::new();
    let mut terminal_shallow = HashSet::new();
    let ci_interests: HashSet<String> = crate::shared_ci::interested_urls(probe).into_iter().collect();
    {
        let mut tiering = state.tiering();
        let memory = &mut tiering.memory;
        let now = Instant::now();
        for (url, result) in &results {
            match result {
                Ok(full) => memory.observe_full(url, full, observation.observed_at(url)),
                Err(err) => memory.observe_error(
                    url,
                    err,
                    ProbeDepth::Full,
                    merging_urls.contains(url),
                    ci_interests.contains(url),
                    now,
                ),
            }
        }
        for (url, result) in shallow_results {
            match result {
                Ok(ShallowProbe::Open {
                    updated_at,
                    in_merge_queue,
                    auto_merge_enabled,
                    is_draft,
                }) => {
                    memory.observe_shallow_with_terminal(
                        &url,
                        updated_at.as_deref(),
                        in_merge_queue || auto_merge_enabled,
                        None,
                        observation.observed_at(&url),
                    );
                    if let Some(is_draft) = is_draft {
                        shallow_draft_states.insert(url, is_draft);
                    }
                    shallow_observed += 1;
                }
                Ok(ShallowProbe::Terminal(terminal)) => {
                    let terminal_kind = match terminal.state {
                        PrLifecycleState::Merged => Some(ObservedTerminal::Merged),
                        PrLifecycleState::ClosedUnmerged => Some(ObservedTerminal::ClosedUnmerged),
                        PrLifecycleState::Open(_) => None,
                    };
                    memory.observe_shallow_with_terminal(
                        &url,
                        terminal.updated_at.as_deref(),
                        terminal.in_merge_queue || terminal.auto_merge_enabled,
                        terminal_kind,
                        observation.observed_at(&url),
                    );
                    if terminal_kind == Some(ObservedTerminal::Merged) && terminal.base_branch_error.is_some() {
                        memory.mark_non_retiring(&url);
                    }
                    shallow_observed += 1;
                    terminal_shallow.insert(url.clone());
                    results.insert(url, Ok(*terminal));
                }
                Err(err) => {
                    memory.observe_error(
                        &url,
                        &err,
                        ProbeDepth::Shallow,
                        merging_urls.contains(&url),
                        ci_interests.contains(&url),
                        now,
                    );
                }
            }
        }
    }
    let unwalked: HashSet<String> = plan
        .shallow
        .iter()
        .filter(|url| !terminal_shallow.contains(*url))
        .chain(plan.backed_off.iter())
        .cloned()
        .collect();

    let tiering = state.tiering();
    log_tier_outcome(
        &TierOutcome::builder()
            .plan(&plan)
            .full_observed(
                plan.full
                    .iter()
                    .filter(|url| matches!(results.get(*url), Some(Ok(_))))
                    .count(),
            )
            .shallow_observed(shallow_observed)
            .full_chunks(
                trace
                    .probe_work(ProbeDepth::Full.chunk_work_kind())
                    .saturating_sub(&full_chunks_before),
            )
            .shallow_chunks(
                trace
                    .probe_work(ProbeDepth::Shallow.chunk_work_kind())
                    .saturating_sub(&shallow_chunks_before),
            )
            .maybe_active_products(tiering.active_products.as_ref())
            .build(),
        &tiering.memory,
        Instant::now(),
    );
    drop(tiering);
    TieredProbe {
        results,
        shallow_draft_states,
        unwalked,
        sequences,
        taken_at: observation.taken_at(),
    }
}
