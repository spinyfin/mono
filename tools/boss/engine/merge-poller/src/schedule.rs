use super::*;

use std::sync::atomic::{AtomicBool, Ordering};

/// Runtime switch for the periodic full sweep and adaptive polling, mirrored
/// from the engine's `merge_poller_sweep` feature flag. Read on every loop
/// iteration so flipping the flag takes effect without a restart.
static SWEEP_ENABLED: AtomicBool = AtomicBool::new(true);

/// Turn the periodic full sweep and adaptive per-PR polling on or off.
pub fn set_sweep_enabled(enabled: bool) {
    let was = SWEEP_ENABLED.swap(enabled, Ordering::Relaxed);
    if was != enabled {
        tracing::info!(enabled, "merge poller: periodic sweep and adaptive polling toggled");
    }
}

/// Whether the periodic full sweep and adaptive polling are enabled.
pub fn sweep_enabled() -> bool {
    SWEEP_ENABLED.load(Ordering::Relaxed)
}

/// Runtime switch for per-URL error backoff, terminal demotion, idle dequeue
/// throttling, CI-only Hot-to-Cold demotion, and stranded-blocked terminal
/// retirement. Mirrored from `merge_poller_error_backoff`. Read on every
/// consumer check so flipping the flag restores the previous behaviour
/// without a restart.
static ERROR_BACKOFF_ENABLED: AtomicBool = AtomicBool::new(true);

#[cfg(test)]
thread_local! {
    /// Per-test override so flag-off unit tests do not race with parallel
    /// tests that need the default-on AtomicBool.
    static ERROR_BACKOFF_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Turn the merge poller's error-backoff and related throttles on or off.
pub fn set_error_backoff_enabled(enabled: bool) {
    #[cfg(test)]
    {
        ERROR_BACKOFF_OVERRIDE.with(|cell| cell.set(Some(enabled)));
    }
    #[cfg(not(test))]
    {
        let was = ERROR_BACKOFF_ENABLED.swap(enabled, Ordering::Relaxed);
        if was != enabled {
            tracing::info!(enabled, "merge poller: error backoff and related throttles toggled");
        }
    }
}

/// Whether per-URL error backoff and the related throttles are on.
pub fn error_backoff_enabled() -> bool {
    #[cfg(test)]
    if let Some(overridden) = ERROR_BACKOFF_OVERRIDE.with(|cell| cell.get()) {
        return overridden;
    }
    ERROR_BACKOFF_ENABLED.load(Ordering::Relaxed)
}

/// Which GitHub-polling arms of [`spawn_loop`] run. With the sweep off, the
/// periodic full sweep, the adaptive per-PR timer and the shared CI
/// observation timer stand down; keyed reconcile requests (which carry
/// merge requests) and the merge-queue observer keep running so merging
/// still works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LoopArms {
    pub full_sweep: bool,
    pub adaptive: bool,
    pub requested: bool,
    pub merge_queue: bool,
}

pub(crate) fn loop_arms(sweep_enabled: bool) -> LoopArms {
    LoopArms {
        full_sweep: sweep_enabled,
        adaptive: sweep_enabled,
        requested: true,
        merge_queue: true,
    }
}

/// Adaptive-polling urgency tier for a single PR (doc `github-event-
/// detection-webhooks-vs-polling-2026-07-08.md` §9 item 3: "adaptive
/// per-PR poll intervals driven by task status, replacing the single
/// 60s global tick"). Derived straight from a PR's own last-observed
/// lifecycle signals — no extra GitHub round trip needed, since
/// [`reconcile_one`] already probed the PR to detect merges, conflicts,
/// and CI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollTier {
    /// Something is actively moving — CI still running, the PR is
    /// merge-queued, or mergeability is conflicting/still being
    /// recomputed. Check back soon.
    Hot,
    /// Steady state: CI has reached a terminal result and the PR merges
    /// cleanly. Nothing GitHub-side is expected to change without a
    /// human action (approving, pushing a fix), so back off.
    Cold,
}

impl PollTier {
    /// This tier's unthrottled cadence — the cadence the tier *means*,
    /// independent of the current quota pressure.
    ///
    /// Hot was 15s; at ~47 open PRs each hot cycle re-probes the whole set,
    /// so a 15s cadence was a structural driver of the personal-token
    /// GraphQL exhaustion. 40s still catches CI/merge-queue transitions
    /// promptly (those settle over minutes, not seconds) while cutting the
    /// hot re-probe rate by ~2.7x.
    ///
    /// Separate from [`Self::interval`] because [`adaptive_poll_adds_freshness`]
    /// compares a tier against the configured full-sweep cadence, and that
    /// comparison must not depend on the throttle multiplier: the multiplier
    /// stretches both sides equally (see the `'wait` loop in [`spawn_loop`]),
    /// so folding it in would cancel out at best and make the predicate
    /// flap with quota pressure at worst.
    pub fn base_interval(self) -> Duration {
        match self {
            PollTier::Hot => Duration::from_secs(40),
            PollTier::Cold => Duration::from_secs(180),
        }
    }

    /// How long to wait before reconciling this PR again. Stretched by
    /// [`rate_limit_throttle_factor`] when the hourly GitHub quota is
    /// running low, so hot PRs back off from their normal 40s cadence
    /// right alongside the full sweep instead of being the adaptive
    /// layer that keeps draining an already-low budget.
    pub fn interval(self) -> Duration {
        let base = self.base_interval();
        let throttle = rate_limit_throttle_factor();
        if throttle > 1.0 { base.mul_f64(throttle) } else { base }
    }
}

/// Whether polling `tier` adaptively buys anything the periodic full sweep
/// at `sweep_interval` does not already provide.
///
/// The adaptive layer and the full sweep probe **the same set of PRs**:
/// [`spawn_loop`] seeds the schedule from the sweep's own candidate walk, so
/// every tracked PR is re-probed once per `sweep_interval` no matter what its
/// adaptive timer does. An adaptive poll therefore only adds freshness when
/// its tier fires *sooner* than the next sweep would have.
///
/// At today's cadences (Hot 40s, Cold 180s, sweep 60s) that makes every Cold
/// adaptive poll pure duplicate spend: the sweep already probed that PR up to
/// three times while its own 180s timer was still counting down, and the poll
/// costs 2 GraphQL points (one probe + one dequeue-events query, each floored
/// to a 1-point minimum regardless of how few nodes a single-PR query asks
/// for). That redundancy — not terminal PRs, which
/// [`poll_tier_for_probe`] already drops — is where the adaptive path's share
/// of the measured 65–115 points/minute burn was going.
///
/// Dropping a Cold PR from the adaptive schedule cannot lengthen detection:
/// its worst case moves from `min(60s sweep, 180s adaptive)` = 60s to
/// `60s sweep` = 60s. If the sweep cadence is ever raised past 180s the
/// predicate flips on its own and Cold PRs start polling adaptively again.
pub(crate) fn adaptive_poll_adds_freshness(tier: PollTier, sweep_interval: Duration) -> bool {
    tier.base_interval() < sweep_interval
}

/// Classify a probed PR's [`PollTier`] from its lifecycle state, or `None`
/// when the PR has reached a terminal state and should be dropped from the
/// adaptive schedule entirely rather than re-probed.
///
/// A `Merged` / `ClosedUnmerged` PR has already been transitioned out of
/// every candidate list by the sweep that observed it, so a further
/// adaptive probe spends GraphQL quota to re-confirm a fact that can no
/// longer change. Returning `None` lets [`PrPollSchedule::reschedule`] stop
/// tracking it immediately (the periodic full sweep remains the backstop if
/// anything ever needs re-discovery), so terminal PRs cost zero between
/// sweeps instead of one trailing Cold probe apiece.
pub(crate) fn poll_tier_for_probe(probe: &PrLifecycleProbe) -> Option<PollTier> {
    match &probe.state {
        PrLifecycleState::Open(open) => {
            if probe.in_merge_queue
                || open.mergeability != OpenPrMergeability::Clean
                || matches!(open.ci, OpenPrCiStatus::InFlight)
            {
                Some(PollTier::Hot)
            } else {
                Some(PollTier::Cold)
            }
        }
        PrLifecycleState::Merged | PrLifecycleState::ClosedUnmerged => None,
    }
}

/// A "no PR is due" placeholder wait — long enough to never race the
/// periodic full-sweep interval or a kick, short enough to stay well
/// under `tokio::time::sleep`'s max duration.
pub(crate) const NO_PR_DUE_WAIT: Duration = Duration::from_secs(60 * 60 * 24 * 365);

/// How far past "due now" [`PrPollSchedule::drain_due_within`] reaches when
/// collecting a batch — the coalescing window that makes batching the
/// adaptive path actually pay.
///
/// Without it, batching is a no-op in practice. Per-PR timers are staggered
/// by whenever each PR was last reconciled, so the due set at any instant is
/// almost always exactly one PR, and a one-PR batch costs the same 2 points
/// as the unbatched call it replaced (GraphQL bills `max(1, nodes/100)`, so a
/// small query saves nothing). The window is what turns "one PR is due" into
/// "these k PRs are due within the next few seconds", and `k` PRs cost
/// `ceil(51k/100) + ceil(20k/100)` points instead of `2k`.
///
/// It can only pull a poll **earlier** than scheduled, never later, so it
/// cannot lengthen detection latency for any PR. Sized at a quarter of the
/// Hot cadence: large enough that a PR pulled forward drags a useful number
/// of neighbours with it, small enough that a Hot PR's effective cadence
/// never drops below 30s. Pulling PRs forward also *self-synchronises* the
/// schedule — every PR in a drained batch is rescheduled to the same instant,
/// so batches accrete members over time rather than dispersing.
pub(crate) const ADAPTIVE_COALESCE_WINDOW: Duration = Duration::from_secs(10);

/// Why a PR holds no adaptive poll slot. Carried into the trace on every
/// exclusion: a PR that quietly stops being polled because of a predicate
/// bug is invisible by construction, so the predicate must say what it
/// dropped and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AdaptiveExclusion {
    /// The probe reported a terminal (merged / closed) PR, or the PR is no
    /// longer a live candidate on any list — [`poll_tier_for_probe`]
    /// returned `None`. Nothing further can change; re-probing spends quota
    /// to re-confirm a fact.
    Terminal,
    /// The PR is still live, but its tier polls no faster than the periodic
    /// full sweep, which re-probes it anyway — see
    /// [`adaptive_poll_adds_freshness`]. Still polled, just by the sweep.
    CoveredByFullSweep,
}

impl AdaptiveExclusion {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            AdaptiveExclusion::Terminal => "terminal_or_no_live_candidate",
            AdaptiveExclusion::CoveredByFullSweep => "covered_by_full_sweep",
        }
    }
}

/// What one PR's probe said about how it should be polled next: its URL and
/// the tier [`poll_tier_for_probe`] derived, or `None` for a terminal PR.
/// Produced by both the full sweep ([`run_one_pass_observed`]) and the
/// batched adaptive reconcile ([`reconcile_batch`]) so the two feed the
/// schedule through one shape.
pub(crate) type PollObservation = (String, Option<PollTier>);

/// In-memory next-poll-time tracker driving the per-PR adaptive interval
/// (doc `github-event-detection-webhooks-vs-polling-2026-07-08.md` §9
/// item 3), replacing the single global tick with a per-PR schedule:
/// hot PRs (CI running, merge-queued) get reconciled on a short cadence
/// while cold ones (steady-state, awaiting a human) back off.
///
/// Purely in-memory and best-effort — it is reconciled against the full
/// sweep's own probe observations after every periodic sweep (see
/// [`PrPollSchedule::apply_sweep_observations`]), and that sweep remains the
/// correctness backstop, so a dropped, evicted, or (after a restart)
/// forgotten entry only means the PR is picked up on the next full sweep —
/// never lost.
///
/// Only PRs whose tier polls *faster* than the sweep hold a slot at all
/// ([`adaptive_poll_adds_freshness`]); for the rest an adaptive poll would
/// re-fetch state the sweep had already fetched more recently.
#[derive(Default)]
pub(crate) struct PrPollSchedule {
    next_poll_at: HashMap<String, Instant>,
}

impl PrPollSchedule {
    /// Earliest scheduled poll across every tracked PR, if any.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.next_poll_at.values().min().copied()
    }

    /// How many PRs currently hold an adaptive poll slot.
    pub(crate) fn tracked(&self) -> usize {
        self.next_poll_at.len()
    }

    /// Remove and return every PR due by `now + window`, earliest first —
    /// the coalescing drain the batched adaptive path runs on (see
    /// [`ADAPTIVE_COALESCE_WINDOW`]).
    ///
    /// Reaching *forward* is what makes the batch non-trivial: with per-PR
    /// timers staggered across the tier interval, "due exactly now" is
    /// almost always a set of one. Everything returned is polled up to
    /// `window` early and never late, so no PR's detection latency grows.
    ///
    /// Ordered by due time (URL breaking ties) so the batch a given schedule
    /// state produces is deterministic — an arbitrary `HashMap` order would
    /// make both the trace and the tests non-reproducible.
    pub(crate) fn drain_due_within(&mut self, now: Instant, window: Duration) -> Vec<String> {
        let cutoff = now + window;
        let mut due: Vec<(Instant, String)> = self
            .next_poll_at
            .iter()
            .filter(|&(_, &at)| at <= cutoff)
            .map(|(url, at)| (*at, url.clone()))
            .collect();
        due.sort();
        let due: Vec<String> = due.into_iter().map(|(_, url)| url).collect();
        for url in &due {
            self.next_poll_at.remove(url);
        }
        due
    }

    /// Record the tier observed for `pr_url`, scheduling its next adaptive
    /// poll — or dropping its slot when an adaptive poll would buy nothing.
    ///
    /// A slot is kept only when the tier polls faster than the full sweep at
    /// `sweep_interval` ([`adaptive_poll_adds_freshness`]). `None` (terminal
    /// PR, or no live candidate on any list) always drops it. Either way the
    /// periodic full sweep keeps probing the PR for as long as it remains a
    /// candidate, so a dropped slot is a dropped *duplicate*, not a dropped
    /// PR — and the drop is logged with its reason so a predicate bug shows
    /// up in the trace rather than as a PR that silently stops progressing.
    pub(crate) fn reschedule(&mut self, pr_url: &str, tier: Option<PollTier>, now: Instant, sweep_interval: Duration) {
        match tier {
            Some(tier) if adaptive_poll_adds_freshness(tier, sweep_interval) => {
                self.next_poll_at.insert(pr_url.to_owned(), now + tier.interval());
            }
            other => {
                let reason = match other {
                    Some(_) => AdaptiveExclusion::CoveredByFullSweep,
                    None => AdaptiveExclusion::Terminal,
                };
                if self.next_poll_at.remove(pr_url).is_some() || reason == AdaptiveExclusion::CoveredByFullSweep {
                    tracing::debug!(
                        pr_url,
                        reason = reason.as_str(),
                        sweep_interval_secs = sweep_interval.as_secs(),
                        "merge poller: PR excluded from the adaptive poll schedule",
                    );
                }
            }
        }
    }

    /// Reconcile the whole schedule against what a full sweep just observed.
    ///
    /// `observations` is every PR the sweep considered, with the tier its
    /// probe implies — so this both *adds* slots for newly-discovered hot PRs
    /// and *retires* slots for PRs that are no longer candidates at all
    /// (absent from `observations` entirely). Replaces the older
    /// "seed a hot default for every candidate URL" pass, which needed a
    /// second read of all four candidate lists and could only ever learn a
    /// PR's real tier by spending an adaptive probe to discover it.
    ///
    /// Existing due times are preserved (`or_insert`): re-stamping every hot
    /// PR's timer on each sweep would let the 60s sweep permanently outrun
    /// the 40s timer it is supposed to be independent of.
    ///
    /// Returns the count of PRs excluded per reason, for the summary log.
    pub(crate) fn apply_sweep_observations(
        &mut self,
        observations: &[PollObservation],
        now: Instant,
        sweep_interval: Duration,
    ) -> AdaptiveExclusionCounts {
        let mut counts = AdaptiveExclusionCounts::default();
        let mut keep: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for (pr_url, tier) in observations {
            match tier {
                Some(tier) if adaptive_poll_adds_freshness(*tier, sweep_interval) => {
                    keep.insert(pr_url.as_str());
                    self.next_poll_at
                        .entry(pr_url.clone())
                        .or_insert_with(|| now + tier.interval());
                }
                other => {
                    let reason = match other {
                        Some(_) => AdaptiveExclusion::CoveredByFullSweep,
                        None => AdaptiveExclusion::Terminal,
                    };
                    counts.record(reason);
                    tracing::debug!(
                        pr_url,
                        reason = reason.as_str(),
                        "merge poller: PR excluded from the adaptive poll schedule",
                    );
                }
            }
        }
        // Retire slots for PRs this sweep no longer considers at all (merged,
        // closed, or otherwise gone from every candidate list). Their next
        // rediscovery, if any, comes from a later sweep's observations.
        self.next_poll_at.retain(|url, _| keep.contains(url.as_str()));
        counts
    }

    /// [`Self::apply_sweep_observations`] for a pass that may have been
    /// abandoned at its budget (`observations` is `None`).
    ///
    /// Only a pass that ran to its end has observations to reconcile
    /// against. An abandoned pass must not be treated as one that observed
    /// nothing: an empty observation set means "no PR is a candidate any
    /// more" and retires every adaptive slot, so the one layer still able
    /// to observe a hot PR between sweeps would go dark exactly when the
    /// sweep itself is failing to finish. `None` leaves the schedule as the
    /// last completed pass built it and returns `None`.
    pub(crate) fn apply_pass_observations(
        &mut self,
        observations: Option<&[PollObservation]>,
        now: Instant,
        sweep_interval: Duration,
    ) -> Option<AdaptiveExclusionCounts> {
        observations.map(|observations| self.apply_sweep_observations(observations, now, sweep_interval))
    }
}

/// Per-reason tally of PRs a sweep's observations excluded from the adaptive
/// schedule. Logged as one line per sweep so "how much is the predicate
/// dropping, and why" is answerable from the trace without reading a
/// debug line per PR.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AdaptiveExclusionCounts {
    pub(crate) terminal: usize,
    pub(crate) covered_by_full_sweep: usize,
}

impl AdaptiveExclusionCounts {
    fn record(&mut self, reason: AdaptiveExclusion) {
        match reason {
            AdaptiveExclusion::Terminal => self.terminal += 1,
            AdaptiveExclusion::CoveredByFullSweep => self.covered_by_full_sweep += 1,
        }
    }

    pub(crate) fn total(self) -> usize {
        self.terminal + self.covered_by_full_sweep
    }
}

/// Multiple of the configured sweep interval after which a detection pass
/// is abandoned mid-flight.
///
/// A pass is *supposed* to be bounded by GitHub round trips: one batched
/// probe, then local DB work. Nothing in it should ever approach three
/// whole sweep cadences. When it does, something is awaiting work that
/// does not belong on the detection path (before this fix, a cube lease +
/// rebase + push per conflicting PR, serially), and the right response is
/// to cut the pass loose and let the next one re-list from the DB — every
/// candidate list is rebuilt from scratch each pass, so nothing is lost.
/// Three rather than one so a genuinely slow-but-progressing pass (a large
/// candidate set behind a sluggish GitHub) still completes.
pub(crate) const PASS_TIMEOUT_MULTIPLIER: u32 = 3;

/// Floor for the pass budget, so a short configured interval (tests, a
/// tuned-down cadence) can't produce a budget a normal pass would trip.
pub(crate) const MIN_PASS_TIMEOUT: Duration = Duration::from_secs(120);

/// Budget for a targeted [`reconcile_one`] — one PR. Much tighter than a
/// full pass.
///
/// A merge-intent review may use 90 seconds, then needs the 5-second
/// subprocess teardown margin; the rest is the same 20 seconds the old
/// 35-second budget left for the source fetch and everything else before the
/// review. The review's own deadline therefore ends a slow run, never this
/// outer one. One review consumes only this PR's budget: the batched budget
/// below adds time per additional PR, and the independent full-sweep,
/// adaptive, and event reconcilers keep servicing other PRs.
pub const RECONCILE_ONE_TIMEOUT: Duration = Duration::from_secs(115);

/// Extra budget a batched reconcile gets per PR beyond the first.
///
/// A batch's GitHub cost is flat in the batch size — two round trips
/// whether it carries 1 PR or 25 — but its *local* work is not: every
/// candidate walks the same DB-writing detection paths [`sweep_one`] runs.
/// So the budget grows with the batch while staying far below a full pass's.
pub(crate) const RECONCILE_BATCH_TIMEOUT_PER_PR: Duration = Duration::from_secs(10);

/// Ceiling for one batched adaptive reconcile. It is the same 180 seconds a
/// full pass gets at the normal 60-second cadence, so a large due set cannot
/// hold the wait loop longer than a full detection pass may. It is separate
/// from [`MIN_PASS_TIMEOUT`] because a batch can contain one 90-second review
/// plus ordinary work for several other PRs; capping at 120 seconds would let
/// that one slow review consume the budget of every PR behind it.
pub(crate) const MAX_RECONCILE_BATCH_TIMEOUT: Duration = Duration::from_secs(180);

/// Time budget for one batched adaptive reconcile of `pr_count` PRs, capped
/// at [`MAX_RECONCILE_BATCH_TIMEOUT`]. The first PR's budget covers a full
/// merge-intent review; each additional PR gets its own ordinary allowance,
/// so one slow review does not use the time the rest of the batch needs.
pub(crate) fn reconcile_batch_budget(pr_count: usize) -> Duration {
    let extra = RECONCILE_BATCH_TIMEOUT_PER_PR * (pr_count.saturating_sub(1)).min(u32::MAX as usize) as u32;
    (RECONCILE_ONE_TIMEOUT + extra).min(MAX_RECONCILE_BATCH_TIMEOUT)
}

/// Hard time budget for one full detection pass at `interval` cadence.
pub(crate) fn pass_budget(interval: Duration) -> Duration {
    interval.saturating_mul(PASS_TIMEOUT_MULTIPLIER).max(MIN_PASS_TIMEOUT)
}

/// A completed pass at least this long has its phase timings logged at
/// `info`. Shorter passes log them at `debug`: a healthy pass is a second
/// or two, and one line a minute saying so is noise.
pub(crate) const SLOW_PASS_LOG_THRESHOLD: Duration = Duration::from_secs(10);

/// Run one detection pass under a hard time budget, and make an overrun
/// loud either way.
///
/// Returns `None` when the budget was exceeded and the pass was dropped
/// mid-flight. Dropping the future cancels it at its next await point; each
/// state write inside a pass is its own synchronous DB transaction, so a
/// cancelled pass leaves no half-written transition — just unprocessed
/// candidates, which remain eligible for later passes (see `walk_order`).
///
/// `trace` is the pass's own phase timing, written by the pass and read
/// here once it has returned or been dropped. Its per-phase cost is
/// published as gauges on every pass and named in the log line of any pass
/// that was slow, overran its cadence, or was abandoned — an abandoned pass
/// names the phase and item it was cut off in.
///
/// The silent version of this was the whole problem: a pass that ran 32
/// minutes over its 60-second cadence produced no log line at all, so the
/// only evidence of the blackout was the *absence* of `merge_poller` output
/// in the trace. A pass that exceeds its own cadence must be loud.
pub(crate) async fn run_pass_within_budget<T, F>(
    label: &'static str,
    budget: Duration,
    cadence: Duration,
    metrics: &Registry,
    trace: &PassTrace,
    pass: F,
) -> Option<T>
where
    F: std::future::Future<Output = T>,
{
    // `tokio::time::Instant` rather than `std::time::Instant`: identical in
    // production, but it tracks the same clock as the `timeout` below, so
    // the overrun accounting is testable under a paused runtime clock.
    let started = tokio::time::Instant::now();
    match crate::pass_environment::observe(trace, cadence, tokio::time::timeout(budget, pass)).await {
        Ok(outcome) => {
            let elapsed = started.elapsed();
            let timings = trace.timings();
            timings.publish(metrics, elapsed);
            if elapsed > cadence {
                PASS_OVERRUN.inc_by(metrics, 1);
                tracing::warn!(
                    label,
                    elapsed_ms = elapsed.as_millis(),
                    cadence_ms = cadence.as_millis(),
                    budget_ms = budget.as_millis(),
                    phases = %timings.breakdown(),
                    "merge poller: detection pass took longer than its own cadence — every tracked PR's \
                     lifecycle went unobserved for that whole window",
                );
            } else if elapsed >= SLOW_PASS_LOG_THRESHOLD {
                tracing::info!(
                    label,
                    elapsed_ms = elapsed.as_millis(),
                    phases = %timings.breakdown(),
                    "merge poller: detection pass phase timings",
                );
            } else {
                tracing::debug!(
                    label,
                    elapsed_ms = elapsed.as_millis(),
                    phases = %timings.breakdown(),
                    "merge poller: detection pass phase timings",
                );
            }
            Some(outcome)
        }
        Err(_) => {
            PASS_TIMED_OUT.inc_by(metrics, 1);
            PASS_OVERRUN.inc_by(metrics, 1);
            let timings = trace.timings();
            timings.publish(metrics, budget);
            let cut_off = timings.in_flight.as_ref();
            tracing::warn!(
                label,
                budget_ms = budget.as_millis(),
                cadence_ms = cadence.as_millis(),
                cut_off_phase = cut_off.map(|phase| phase.phase.as_str()),
                cut_off_item = cut_off.and_then(|phase| phase.item.as_deref()),
                items_unfinished = timings.items_unfinished(),
                phases = %timings.breakdown(),
                "merge poller: detection pass exceeded its time budget and was abandoned mid-flight; \
                 unfinished observations remain retryable; attendance rotation prioritizes unattempted candidates",
            );
            None
        }
    }
}

/// [`run_pass_within_budget`]'s counterpart for the targeted reconcile,
/// which returns per-PR tiers alongside its outcome. `None` means the
/// reconcile blew [`reconcile_batch_budget`] and was dropped.
///
/// An abandoned batch leaves its PRs with no adaptive slot (they were
/// already drained out of the schedule) until the next full sweep's
/// observations re-add them — the same backstop a timed-out single-PR
/// reconcile has always relied on.
pub(crate) async fn reconcile_batch_within_budget<F>(
    metrics: &Registry,
    reconcile: F,
    pr_urls: &[String],
) -> Option<(SweepOutcome, Vec<PollObservation>)>
where
    F: std::future::Future<Output = (SweepOutcome, Vec<PollObservation>)>,
{
    let budget = reconcile_batch_budget(pr_urls.len());
    match tokio::time::timeout(budget, reconcile).await {
        Ok(result) => Some(result),
        Err(_) => {
            PASS_TIMED_OUT.inc_by(metrics, 1);
            PASS_OVERRUN.inc_by(metrics, 1);
            tracing::warn!(
                pr_count = pr_urls.len(),
                pr_urls = ?pr_urls,
                budget_ms = budget.as_millis(),
                "merge poller: targeted reconcile exceeded its time budget and was abandoned; \
                 the periodic full sweep remains the backstop for these PRs",
            );
            None
        }
    }
}

/// Increment every per-sweep metric from `outcome`. Shared by the
/// periodic full sweep and the targeted [`reconcile_one`] paths in
/// [`spawn_loop`] so adaptive/targeted transitions are counted exactly
/// like full-sweep ones.
pub(crate) fn record_sweep_metrics(metrics: &Registry, outcome: &SweepOutcome) {
    MERGED.inc_by(metrics, outcome.merged as u64);
    CONFLICT_FLAGGED.inc_by(metrics, outcome.conflict_flagged as u64);
    CONFLICT_CLEARED.inc_by(metrics, outcome.conflict_cleared as u64);
    PR_RECHECK_RECOVERED.inc_by(metrics, outcome.pr_recheck_recovered as u64);
    PR_RECHECK_UNRESOLVED.inc_by(metrics, outcome.pr_recheck_unresolved as u64);
    MERGE_QUEUE_REBOUNCED.inc_by(metrics, outcome.merge_queue_rebounced as u64);
    LATE_PR_RECOVERED.inc_by(metrics, outcome.late_pr_recovered as u64);
    REVISION_INVALIDATED.inc_by(metrics, outcome.revision_invalidated as u64);
    WORKER_STOPPED_ON_REVIEW.inc_by(metrics, outcome.worker_stopped_on_review as u64);
    COMMENTS_REOPENED.inc_by(metrics, outcome.comments_reopened as u64);
    TRUNK_EPISODES_ADOPTED.inc_by(metrics, outcome.trunk_episodes_adopted as u64);
    REVIEW_ADMISSION_RECOVERED.inc_by(metrics, outcome.review_admission_recovered as u64);
    REVIEW_ADMISSION_DEFERRED.inc_by(metrics, outcome.review_admission_still_deferred as u64);
    REVIEW_BATCH_REAPED.inc_by(metrics, outcome.review_batches_reaped as u64);
    REVIEW_POOL_RESERVED_UNITS.set(metrics, outcome.reserved_review_units);
    REVIEW_POOL_DEFERRED_PRE_MERGE.set(metrics, outcome.deferred_pre_merge_count as i64);
}

/// Whether a kick arriving at `now` should start a full sweep rather than
/// being absorbed into the post-sweep quiesce window.
pub(crate) fn kick_clears_quiesce(last_run_at: Instant, now: Instant, window: Duration) -> bool {
    now.saturating_duration_since(last_run_at) >= window
}

/// What a poller loop runs against: the services it calls on every pass.
#[derive(bon::Builder)]
pub struct LoopServices<C> {
    pub cube_client: Arc<dyn CubeClient>,
    pub completion_handler: Arc<C>,
    pub trunk_queue_api: Arc<dyn crate::trunk_queue_poller::TrunkQueueApi>,
    /// Conflict handling, design-doc maintenance, population and the optional
    /// passes that ride the full-sweep cadence.
    pub host: Arc<dyn SweepHost>,
    /// The active products: the product selected in the app plus any named
    /// by dispatch focus; read before every pass to decide which PRs that
    /// pass probes in full.
    pub active_products: Arc<dyn ActiveProducts>,
    /// Where the loop reports that full detection passes are being
    /// abandoned, for the engine health report.
    pub detection_stall: Arc<DetectionStallSignal>,
    /// Where the loop reports that CI is not moving across open PRs, for the
    /// live engine conditions registry.
    #[builder(default = crate::ci_stall::ci_stall_signal())]
    pub ci_stall: Arc<crate::ci_stall::CiStallSignal>,
    /// Optional per-loop CI log reader factory override for isolated-engine tests.
    pub ci_log_reader_factory: Option<crate::ci_watch::SharedCiLogReaderFactory>,
    /// Optional per-loop PR diff summary fetcher override for isolated-engine tests.
    pub pr_diff_fetcher: Option<crate::ci_watch::PrDiffSummaryFetcher>,
}

/// Services for the keyed request path, also used by event-driven regressions.
#[derive(bon::Builder)]
pub struct PrReconcileServices<'a> {
    work_db: &'a WorkDb,
    probe: &'a dyn MergeProbe,
    publisher: &'a dyn ExecutionPublisher,
    cube_client: Option<&'a dyn CubeClient>,
    completion_handler: Option<&'a dyn CompletionRequests>,
    host: Option<&'a dyn SweepHost>,
    #[builder(default)]
    due: Vec<String>,
}

/// Reconcile a keyed readiness event independently of broad-sweep quiescence.
/// The caller keeps a closed subscription out of its select loop.
pub async fn handle_pr_reconcile_request(
    event: Option<Event>,
    closed: &mut bool,
    services: PrReconcileServices<'_>,
    metrics: &Registry,
) -> Option<Vec<PollObservation>> {
    let pr_url = match event {
        Some(Event::PrReconcileRequested { pr_url }) => pr_url,
        Some(_) => {
            tracing::warn!("unexpected event on PR reconcile subscription");
            return None;
        }
        None => {
            *closed = true;
            tracing::warn!("PR reconcile subscription closed; periodic sweep remains the backstop");
            return None;
        }
    };
    let mut requested = vec![pr_url.clone()];
    requested.extend(services.due.into_iter().filter(|url| url != &pr_url));
    let (outcome, observations) = reconcile_batch_within_budget(
        metrics,
        gh_scope(
            callers::MERGE_POLLER_REQUESTED,
            reconcile_batch(
                services.work_db,
                services.probe,
                services.publisher,
                services.cube_client,
                services.completion_handler,
                services.host,
                &requested,
            ),
        ),
        &requested,
    )
    .await?;
    record_sweep_metrics(metrics, &outcome);
    if outcome.total_transitions() > 0 {
        tracing::info!(
            pr_url,
            pr_count = requested.len(),
            transitions = outcome.total_transitions(),
            "merge poller: PrReconcileRequested reconcile transitions",
        );
    }
    Some(observations)
}

/// Spawn a tokio task that runs [`run_one_pass`] forever at `interval`.
/// The returned `JoinHandle` is detached by callers — the poller has no
/// shutdown path.
///
/// Startup sweep (`chore-lifecycle-pr-closed-unmerged.md` Q9 /
/// `merge-conflict-handling-in-review.md` Phase 6 #17): the first
/// `run_one_pass` fires immediately on spawn so any chore whose PR
/// merged or developed a conflict while the engine was offline gets
/// reconciled on boot. The sweep runs inside the spawned task so
/// engine startup isn't blocked on `gh`; subsequent full sweeps are
/// gated behind `interval`, which remains the correctness backstop
/// (doc `github-event-detection-webhooks-vs-polling-2026-07-08.md` §8):
/// it re-discovers any PR the adaptive/targeted paths below missed.
///
/// Between full sweeps, an in-memory [`PrPollSchedule`] drives a
/// per-PR adaptive timer (doc §9 item 3) that calls [`reconcile_batch`]
/// on just the PRs that are due, instead of every PR sharing the single
/// `interval` tick. Two properties keep that layer from costing more than
/// it is worth:
///
///   - only PRs whose tier fires sooner than the next full sweep hold a
///     slot ([`adaptive_poll_adds_freshness`]) — the rest are already being
///     probed by the sweep at least as often;
///   - everything due within [`ADAPTIVE_COALESCE_WINDOW`] goes out as one
///     batched pair of GraphQL queries, because GitHub's 1-point floor
///     makes N single-PR queries cost N times an N-PR query.
///
/// The schedule is reconciled against the sweep's own probe observations
/// after each full sweep, so a newly-hot PR gets a slot without a discovery
/// probe and a PR that has gone cold or terminal loses one.
///
/// `kick` is a shared [`Notify`] the caller can fire (via
/// [`Notify::notify_one`]) to request an immediate out-of-band full
/// sweep. Kicks received within the 15 s quiesce window after the most
/// recent full sweep are silently dropped — the periodic tick will pick
/// up the change soon enough and rapid window-toggle events don't
/// result in repeated GitHub API calls.
///
/// `pr_reconcile_requests` is the keyed companion to the broad `kick`:
/// a subscription to the [`Event::PrReconcileRequested`] topic. Local writes
/// can follow a sweep immediately, so these requests are never discarded by
/// the broad kick's quiesce window. Each received event reconciles
/// just its named PR via [`reconcile_one`] rather than triggering a full
/// sweep.
///
/// The Trunk merge-queue observer
/// ([`crate::trunk_queue_poller::TrunkQueueProbe`]) rides this same loop
/// rather than running free: it gets its own arm in the wait `select!`,
/// driven by its own cadence tiers, so it inherits this task's lifetime
/// and publisher plumbing while keeping its 15 s/30 s cadence independent
/// of the 60 s full-sweep tick.
pub fn spawn_loop<C: CompletionRequests + 'static>(
    work_db: Arc<WorkDb>,
    probe: Arc<dyn MergeProbe>,
    publisher: Arc<dyn ExecutionPublisher>,
    services: LoopServices<C>,
    interval: Duration,
    metrics: Arc<Registry>,
    // (broad kick, keyed PrReconcileRequested subscription) — bundled to
    // keep the parameter count under clippy::too_many_arguments.
    kicks: (Arc<Notify>, boss_event_bus::Subscription),
) -> tokio::task::JoinHandle<()> {
    let LoopServices {
        cube_client,
        completion_handler,
        trunk_queue_api,
        host,
        active_products,
        detection_stall,
        ci_stall,
        ci_log_reader_factory,
        pr_diff_fetcher,
    } = services;
    let (kick, mut pr_reconcile_requests) = kicks;
    let poll_loop = async move {
        let quiesce_window = Duration::from_secs(15).min(interval / 4);
        let mut schedule = PrPollSchedule::default();
        // Phase timing and the walk rotations, kept across passes and
        // outside each pass future so both survive a pass dropped at its
        // budget.
        let pass_state = PassState::with_ci_stall_signal(ci_stall);
        let mut pr_requests_closed = false;
        // The queue's own conflict evictions go straight to the host's conflict
        // lane: GitHub often still calls such a PR mergeable.
        let mut trunk_probe = crate::trunk_queue_poller::TrunkQueueProbe::new()
            .with_conflict_lane(Arc::clone(&host) as Arc<dyn crate::host::ConflictHandling>);
        let mut passes = host.start_passes();
        // Conflict remediation runs on the host's bounded background tasks, never
        // on this detection path; see `SweepHost::on_conflict_detected`.
        let budget = pass_budget(interval);
        loop {
            // With the sweep flag off no full sweep runs: the wait loop below
            // still serves keyed reconcile requests and the merge-queue
            // observer, and re-checks the flag each interval.
            let last_run_at = if !loop_arms(sweep_enabled()).full_sweep {
                Instant::now()
            } else {
                // Refresh the shared-token budget from GitHub before probing so
                // this sweep's cadence reflects spend by every consumer (siblings,
                // the release job, ad-hoc `gh`) — not just the poller's own last
                // batch — and so the first sweep on boot isn't blind at the
                // `i64::MAX` sentinel. Free (0 GraphQL points) and best-effort.
                gh_scope(callers::MERGE_POLLER_BUDGET_REFRESH, refresh_rate_limit_budget()).await;
                pass_state.set_active_products(active_products.active_product_ids().await);
                // Ahead of the pass so its stranded-attempt rescue never hands a
                // granted attempt to a worker without the coordinator's focus.
                crate::resume_reserved_coordinator_attempts(work_db.as_ref(), publisher.as_ref(), &GhPrStateChecker)
                    .await;
                // Scoped so every GitHub call this pass makes — including the
                // ones inside helpers the adaptive path also uses — is
                // attributed to the batched full sweep rather than blended
                // with the per-PR path below. The two have very different
                // per-point efficiency, and a single "merge_poller" bucket
                // would confirm whichever culprit you already suspected.
                let completed = run_pass_within_budget(
                    "full_sweep",
                    budget,
                    interval,
                    &metrics,
                    pass_state.trace(),
                    gh_scope(
                        callers::MERGE_POLLER_SWEEP,
                        run_one_pass_tracked(
                            work_db.as_ref(),
                            probe.as_ref(),
                            publisher.as_ref(),
                            SweepHandlers {
                                cube_client: Some(cube_client.as_ref()),
                                completion_handler: Some(completion_handler.as_ref()),
                                host: Some(host.as_ref()),
                                parked_ids: None,
                            },
                            &pass_state,
                            budget,
                        ),
                    ),
                )
                .await;
                let last_run_at = Instant::now();
                // An abandoned pass, or a pass that yielded at the open-walk
                // reserve with open PRs still unwalked, is a health signal: it
                // stays on the engine health report until a pass walks every
                // open candidate.
                record_pass_result(
                    &detection_stall,
                    completed.is_some(),
                    &pass_state.trace().timings(),
                    budget,
                    boss_engine_utils::epoch_time::now_epoch_secs(),
                );
                let (outcome, observations) = match completed {
                    Some((outcome, observations)) => (outcome, Some(observations)),
                    None => (SweepOutcome::default(), None),
                };
                record_sweep_metrics(&metrics, &outcome);
                if outcome.total_transitions() > 0 || outcome.pr_recheck_unresolved > 0 {
                    tracing::info!(
                        merged = outcome.merged,
                        conflict_flagged = outcome.conflict_flagged,
                        conflict_cleared = outcome.conflict_cleared,
                        ci_flagged = outcome.ci_flagged,
                        ci_cleared = outcome.ci_cleared,
                        pr_recheck_recovered = outcome.pr_recheck_recovered,
                        pr_recheck_unresolved = outcome.pr_recheck_unresolved,
                        merge_queue_rebounced = outcome.merge_queue_rebounced,
                        late_pr_recovered = outcome.late_pr_recovered,
                        revision_invalidated = outcome.revision_invalidated,
                        worker_stopped_on_review = outcome.worker_stopped_on_review,
                        comments_reopened = outcome.comments_reopened,
                        closed_unmerged = outcome.closed_unmerged,
                        orphaned_revisions_settled = outcome.orphaned_revisions_settled,
                        trunk_episodes_adopted = outcome.trunk_episodes_adopted,
                        "merge poller: sweep transitions",
                    );
                }

                // Reconcile the adaptive schedule against what this sweep just
                // probed. The sweep already knows every candidate's tier — it
                // took the probe — so the schedule is driven from that instead
                // of re-reading all four candidate lists and seeding a Hot
                // guess that costs an adaptive probe to correct.
                //
                // PRs the sweep covers at least as promptly as their own tier
                // would (every Cold PR, at today's 60s sweep vs 180s Cold) hold
                // no slot at all: an adaptive poll for them is a duplicate of a
                // probe the sweep just made. They are still polled — by the
                // sweep, sooner — and every exclusion is logged with its reason.
                //
                // An abandoned pass has no observations, and the schedule is
                // left as the last completed pass built it — see
                // `apply_pass_observations`.
                if let Some(exclusions) =
                    schedule.apply_pass_observations(observations.as_deref(), last_run_at, interval)
                {
                    ADAPTIVE_TRACKED.set(&metrics, schedule.tracked() as i64);
                    if exclusions.total() > 0 || schedule.tracked() > 0 {
                        tracing::debug!(
                            adaptive_tracked = schedule.tracked(),
                            observed = observations.as_ref().map_or(0, Vec::len),
                            excluded_terminal = exclusions.terminal,
                            excluded_covered_by_full_sweep = exclusions.covered_by_full_sweep,
                            "merge poller: adaptive poll schedule reconciled against sweep observations",
                        );
                    }
                }

                // Layer 4: piggyback the speculative conflict-prediction
                // sweep on this same full-sweep cadence. Gated by its own
                // feature flag (default OFF) — off, this is a single cheap
                // local-DB read with no cube/GitHub activity.
                if completion_handler.speculative_conflict_prediction_enabled() {
                    // Parked rows are not nominated: a prediction exists only to
                    // act on the PR it concerns.
                    match work_db.list_chores_pending_upkeep_check() {
                        Ok(candidates) => {
                            gh_scope(
                                callers::SPECULATIVE_CONFLICT,
                                passes.run_speculative_pass(
                                    work_db.as_ref(),
                                    cube_client.as_ref(),
                                    &metrics,
                                    &candidates,
                                ),
                            )
                            .await;
                        }
                        Err(err) => {
                            tracing::warn!(?err, "merge poller: failed to list candidates for speculative sweep");
                        }
                    }
                }

                // Layer 4: stacked-PR auto-structuring. Also piggybacks on
                // the full-sweep cadence and its own default-OFF feature flag —
                // off, this block is skipped entirely (not even the local-DB
                // read below runs). On, `stacking_pass_due` gates the
                // local-DB read too, so throttled ticks (most of them —
                // `run_stacking_pass` self-throttles to at most one
                // `gh`-fetching pass per its own interval) do neither the DB
                // read nor the sweep; co-scheduling it here is safe regardless
                // of how often the loop ticks.
                if completion_handler.stacked_pr_auto_structuring_enabled() && passes.stacking_pass_due(Instant::now())
                {
                    // Parked rows are not offered a stack: restructuring a PR is upkeep.
                    match work_db.list_chores_pending_upkeep_check() {
                        Ok(candidates) => {
                            gh_scope(
                                callers::STACKED_PR_STRUCTURING,
                                passes.run_stacking_pass(work_db.as_ref(), publisher.as_ref(), &metrics, &candidates),
                            )
                            .await;
                        }
                        Err(err) => {
                            tracing::warn!(?err, "merge poller: failed to list candidates for stacking sweep");
                        }
                    }
                }
                last_run_at
            };

            // Wait for the periodic full-sweep interval, an activation
            // kick, a targeted kick, or the next PR's adaptive poll time —
            // whichever comes first. Kicks received within the quiesce
            // window are silently absorbed — the inner loop keeps
            // listening so the first kick that arrives after the window
            // has elapsed triggers a pass immediately. The adaptive-timer
            // and targeted-kick arms never `break 'wait`: reconciling one
            // PR is not a full sweep, so neither resets `last_run_at` or
            // the full-sweep quiesce clock — they just reschedule that PR
            // and keep waiting.
            'wait: loop {
                let now = Instant::now();
                let elapsed = now.duration_since(last_run_at);
                // Stretch the full-sweep cadence alongside the per-PR
                // adaptive tiers (`PollTier::interval`) once the hourly
                // GitHub quota is running low — see
                // `rate_limit_throttle_factor`. A no-op (factor 1.0) once
                // quota is healthy.
                let throttle = rate_limit_throttle_factor();
                let effective_interval = if throttle > 1.0 {
                    interval.mul_f64(throttle)
                } else {
                    interval
                };
                let remaining_interval = effective_interval.saturating_sub(elapsed);
                let pr_wait = schedule
                    .next_due()
                    .map(|at| at.saturating_duration_since(now))
                    .unwrap_or(NO_PR_DUE_WAIT);
                // The Trunk observer's own cadence: 15s while an entry is
                // testing, 30s while entries only wait, and a bare
                // local-DB rescan when nothing is enqueued. Deliberately
                // NOT folded into `remaining_interval`: it must be able to
                // tick faster than the 60s full sweep without dragging the
                // GitHub probe (and its API quota) along with it.
                let trunk_wait = trunk_probe.next_wake_at(now).saturating_duration_since(now);
                let arms = loop_arms(sweep_enabled());
                tokio::select! {
                    _ = crate::shared_ci::wait_for_due(probe.as_ref()), if arms.adaptive => {
                        let mut due = crate::shared_ci::due_within(probe.as_ref(), ADAPTIVE_COALESCE_WINDOW);
                        for extra in schedule.drain_due_within(Instant::now(), ADAPTIVE_COALESCE_WINDOW) {
                            if !due.contains(&extra) {
                                due.push(extra);
                            }
                        }
                        if !due.is_empty() {
                            record_adaptive_batch(&metrics, due.len());
                            if let Some((outcome, observations)) = reconcile_batch_within_budget(
                                &metrics,
                                gh_scope(callers::MERGE_POLLER_ADAPTIVE, crate::sweep::reconcile_batch_with_state(
                                    work_db.as_ref(),
                                    probe.as_ref(),
                                    publisher.as_ref(),
                                    SweepHandlers {
                                        cube_client: Some(cube_client.as_ref()),
                                        completion_handler: Some(completion_handler.as_ref()),
                                        host: Some(host.as_ref()),
                                        parked_ids: None,
                                    },
                                    Some(&pass_state),
                                    &due,
                                )),
                                &due,
                            ).await {
                                record_sweep_metrics(&metrics, &outcome);
                                let now = Instant::now();
                                for (pr_url, tier) in &observations {
                                    schedule.reschedule(pr_url, *tier, now, interval);
                                }
                                ADAPTIVE_TRACKED.set(&metrics, schedule.tracked() as i64);
                            }
                        }
                        if let Some(service) = probe.ci_observations() {
                            service.defer_due();
                        }
                    }
                    _ = tokio::time::sleep(remaining_interval) => {
                        break 'wait;
                    }
                    _ = tokio::time::sleep(trunk_wait), if arms.merge_queue => {
                        // Rides the poller's loop but ticks on its own
                        // faster cadence, so it gets its own bucket
                        // rather than inflating the sweep's.
                        let outcome = gh_scope(
                            callers::TRUNK_QUEUE_POLLER,
                            trunk_probe.run_pass(
                                &crate::trunk_queue_poller::TrunkSweepContext {
                                    contract_fetcher: &crate::queue_ci_contract::ProviderFetcher,
                                    work_db: work_db.as_ref(),
                                    publisher: publisher.as_ref(),
                                    api: trunk_queue_api.as_ref(),
                                },
                                Instant::now(),
                            ),
                        ).await;
                        crate::trunk_queue_poller::record_pass_metrics(&metrics, &outcome);
                        if outcome.is_noteworthy() {
                            tracing::info!(
                                queues_probed = outcome.queues_probed,
                                entry_lookups = outcome.entry_lookups,
                                state_writes = outcome.state_writes,
                                intents_retired = outcome.intents_retired,
                                probe_failures = outcome.probe_failures,
                                attentions_filed = outcome.attentions_filed,
                                "merge poller: trunk queue pass",
                            );
                        }
                    }
                    _ = tokio::time::sleep(pr_wait), if arms.adaptive => {
                        // Everything due within the coalescing window goes
                        // out as ONE batch. The un-batched predecessor
                        // reconciled the due set one PR at a time, and a
                        // single-PR GraphQL query costs the same 1-point
                        // minimum as a 25-PR one — so per-PR reconciling
                        // spent 2 points per PR while the batched sweep
                        // spent ~1 point per *hundred nodes* across all of
                        // them. Reaching forward by the window is what makes
                        // the due set bigger than one; see
                        // `ADAPTIVE_COALESCE_WINDOW`.
                        let mut due = schedule.drain_due_within(Instant::now(), ADAPTIVE_COALESCE_WINDOW);
                        let ci_due = crate::shared_ci::due_within(probe.as_ref(), ADAPTIVE_COALESCE_WINDOW);
                        let drained_shared_ci = !ci_due.is_empty();
                        for extra in ci_due {
                            if !due.contains(&extra) {
                                due.push(extra);
                            }
                        }
                        if due.is_empty() {
                            continue;
                        }
                        record_adaptive_batch(&metrics, due.len());
                        // Bounded like the full sweep: this runs inside
                        // the wait `select!`, so an unbounded reconcile
                        // stalls the trunk observer, the activation kick,
                        // and every other PR's adaptive timer with it.
                        //
                        // Its own gh scope, kept distinct from the sweep's:
                        // the two paths have very different per-point
                        // efficiency, and one blended bucket would confirm
                        // whichever culprit you already suspected.
                        let Some((outcome, observations)) = reconcile_batch_within_budget(
                            &metrics,
                            gh_scope(
                                callers::MERGE_POLLER_ADAPTIVE,
                                crate::sweep::reconcile_batch_with_state(
                                    work_db.as_ref(),
                                    probe.as_ref(),
                                    publisher.as_ref(),
                                    SweepHandlers {
                                        cube_client: Some(cube_client.as_ref()),
                                        completion_handler: Some(completion_handler.as_ref()),
                                        host: Some(host.as_ref()),
                                        parked_ids: None,
                                    },
                                    Some(&pass_state),
                                    &due,
                                ),
                            ),
                            &due,
                        )
                        .await
                        else {
                            // Timed out: these PRs hold no adaptive slot for
                            // now; the next full sweep's observations re-add
                            // the ones that still warrant one.
                            if drained_shared_ci
                                && let Some(service) = probe.ci_observations()
                            {
                                service.defer_due();
                            }
                            continue;
                        };
                        if drained_shared_ci
                            && let Some(service) = probe.ci_observations()
                        {
                            service.defer_due();
                        }
                        record_sweep_metrics(&metrics, &outcome);
                        if outcome.total_transitions() > 0 {
                            tracing::info!(
                                pr_count = due.len(),
                                merged = outcome.merged,
                                conflict_flagged = outcome.conflict_flagged,
                                conflict_cleared = outcome.conflict_cleared,
                                ci_flagged = outcome.ci_flagged,
                                ci_cleared = outcome.ci_cleared,
                                merge_queue_rebounced = outcome.merge_queue_rebounced,
                                "merge poller: batched adaptive reconcile transitions",
                            );
                        }
                        let now = Instant::now();
                        for (pr_url, tier) in &observations {
                            schedule.reschedule(pr_url, *tier, now, interval);
                        }
                        ADAPTIVE_TRACKED.set(&metrics, schedule.tracked() as i64);
                    }
                    _ = kick.notified() => {
                        let now = Instant::now();
                        let since_last = now.saturating_duration_since(last_run_at);
                        if kick_clears_quiesce(last_run_at, now, quiesce_window) {
                            tracing::debug!(
                                since_last_ms = since_last.as_millis(),
                                "merge poller: activation kick → immediate sweep",
                            );
                            break 'wait;
                        }
                        tracing::debug!(
                            since_last_ms = since_last.as_millis(),
                            quiesce_ms = quiesce_window.as_millis(),
                            "merge poller: kick within quiesce window, absorbing",
                        );
                    }
                    event = pr_reconcile_requests.recv(), if arms.requested && !pr_requests_closed => {
                        // Due passengers retain the batched query savings of the adaptive path.
                        let due = if arms.adaptive && matches!(&event, Some(Event::PrReconcileRequested { .. })) {
                            schedule.drain_due_within(Instant::now(), ADAPTIVE_COALESCE_WINDOW)
                        } else {
                            Vec::new()
                        };
                        let services = PrReconcileServices::builder()
                            .work_db(work_db.as_ref()).probe(probe.as_ref()).publisher(publisher.as_ref())
                            .cube_client(cube_client.as_ref()).completion_handler(completion_handler.as_ref())
                            .host(host.as_ref()).due(due).build();
                        if let Some(observations) = handle_pr_reconcile_request(
                            event, &mut pr_requests_closed, services, &metrics,
                        ).await {
                            let now = Instant::now();
                            for (url, tier) in &observations {
                                schedule.reschedule(url, *tier, now, interval);
                            }
                            ADAPTIVE_TRACKED.set(&metrics, schedule.tracked() as i64);
                        }
                    }
                }
            }
        }
    };
    boss_task_scope::spawn(crate::ci_watch::with_poller_ci_overrides(
        ci_log_reader_factory,
        pr_diff_fetcher,
        Box::pin(poll_loop),
    ))
}
