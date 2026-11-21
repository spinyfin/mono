//! Circuit breaker for the auto-nudge ("produce a PR") loop.
//!
//! Background: when a worker stops without the engine being able to
//! finalize a PR, the on-Stop handler queues a probe ("produce a PR" /
//! "push to the existing PR" / etc.) and waits for the next Stop. If the
//! worker keeps stopping without changing state — e.g. a
//! `ci_remediation` worker whose chore already has a merged PR, so there
//! is genuinely nothing for it to do — the handler would re-queue the
//! same nudge forever. That is exactly the Worf incident
//! (`exec_18b3945c5b7d7e78_1b`): the worker was nudged 20 times and
//! replied with the same already-merged PR URL 19 times before going
//! idle, never accepted, never parked.
//!
//! This breaker caps *consecutive unproductive* nudges per execution.
//! "Unproductive" is defined deterministically by the caller via a
//! `fingerprint` string that encodes the work state at nudge time (the
//! bound PR's head SHA, "no PR", etc.). When two consecutive nudges
//! carry the same fingerprint the worker made no progress, so the count
//! advances; a different fingerprint means progress (new commit, PR
//! opened, transition) and resets the count. Once the cap is exhausted
//! the caller parks the execution instead of nudging again.
//!
//! It also debounces *identical* nudges in time (`MIN_RENUDGE_INTERVAL`):
//! a Stop hook fires after every worker turn, and a worker that's told
//! "say so if there's nothing left to do" and complies produces a new
//! Stop within seconds of the previous one. Re-sending the same probe
//! text on that immediate next Stop can't possibly have new information —
//! the only way the fingerprint could legitimately have changed is
//! external state (CI, a merge queue) moving, which takes longer than a
//! worker's reply turn. Without this, three unproductive-but-legitimate
//! nudges (e.g. "your PR is queued for merge, wait") burn the whole
//! circuit-breaker budget in under a minute and park/abandon an execution
//! that was actually finished (2026-07-14 incident,
//! exec_18c21b03972f3920_49: three identical "push to the existing PR"
//! probes fired at 08:59:24Z/:33Z/:41Z — 8-9s apart — against a revision
//! that had already pushed and re-enqueued its PR for auto-merge).
//!
//! **A nudge counts only once the worker was given it.** The breaker judges
//! a worker by what it did with the nudges it received, so a nudge the
//! worker was never shown is not evidence of anything. `record` charges a
//! nudge when it is issued; the caller must not issue the next one while
//! that one is still on its way (queued, or written and waiting for the
//! driver to start a turn on it), and must hand back any nudge that never
//! arrived through [`NudgeBreaker::settle_undelivered`]. Only confirmed
//! deliveries contribute to the next breaker decision.
//!
//! Nudges that keep failing to arrive are bounded separately
//! ([`NudgeBreaker::delivery_failures`]), so a pane that cannot be written
//! to still ends the attempt, as a delivery failure rather than as an
//! unresponsive worker.
//!
//! State is in-memory only, mirroring [`crate::pr_url_capture`]: the
//! probe FIFO it guards also lives in memory, so an engine restart
//! resets the whole nudge loop anyway. Durability across restarts is
//! intentionally not a goal here.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default cap on consecutive unproductive auto-nudges before the
/// breaker trips. After this many nudges that produce no state change,
/// the engine parks the execution rather than nudging again.
pub const DEFAULT_MAX_UNPRODUCTIVE_NUDGES: u32 = 3;

/// Absolute, cross-fingerprint cap on nudges sent for a single execution.
/// Unlike `max` in [`NudgeBreaker::record`] (which only bounds a run of
/// *identical* fingerprints), this counts every nudge ever sent for the
/// execution id and never resets on a fingerprint change. It exists as a
/// backstop of last resort: whatever produces a fingerprint that keeps
/// changing between nudges — a flapping state detector, a probe reading
/// drifting values, a caller composing the fingerprint from something that
/// varies without real progress — must still terminate. An unbounded nudge
/// loop is never correct, regardless of what the per-fingerprint state
/// detector concludes.
pub const ABSOLUTE_MAX_NUDGES: u32 = 12;

/// Minimum time that must elapse between two nudges sent at the same
/// fingerprint. A Stop that would otherwise re-send an identical probe
/// before this interval has passed is told to wait quietly instead —
/// see the module docs for why. This does not consume any part of the
/// `max`/`ABSOLUTE_MAX_NUDGES` budget: it only paces how fast that
/// budget can be spent, so a worker that is genuinely stuck is still
/// nudged (and eventually parked) at the same total count, just not
/// faster than external state could plausibly have changed.
pub const MIN_RENUDGE_INTERVAL: Duration = Duration::from_secs(boss_engine_storage_values::AUTOMATION_DEBOUNCE_SECS);

/// Time since issue after which an unwritten nudge may be withdrawn when
/// the worker is idle. Time spent busy also counts toward this deadline.
///
/// A nudge for an idle worker is written on the boundary that issued it or
/// by the next recurring sweep, and a written one is confirmed or settled as
/// failed within about a minute and a half. One still not written after five
/// re-nudge intervals is not on its way: every attempt to write it is being
/// refused or is failing. This bound is what keeps such a nudge from holding
/// the ladder forever while undelivered nudges do not count toward the cap.
/// Giving it up counts as a delivery failure, so a pane that can never be
/// written to still ends the attempt.
pub const NUDGE_DELIVERY_DEADLINE: Duration = Duration::from_secs(5 * 60);

/// Decision returned by [`NudgeBreaker::record`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NudgeDecision {
    /// The nudge is allowed to fire. `count` is the number of
    /// consecutive unproductive nudges including this one (1-based).
    Proceed { count: u32 },
    /// The breaker has tripped: the cap of consecutive unproductive
    /// nudges has already been sent. The caller must park the execution
    /// and must NOT nudge again. `count` is the number of nudges
    /// already sent at this fingerprint (== the configured cap).
    Trip { count: u32 },
    /// The same fingerprint was nudged less than `MIN_RENUDGE_INTERVAL`
    /// ago. The caller must NOT send a probe and must NOT count this as
    /// a nudge (neither `count` nor `total_count` advance) — it should
    /// simply let the execution sit quietly until either state changes
    /// (a fresh fingerprint) or the interval elapses and the same
    /// fingerprint is recorded again.
    TooSoon { since_last: Duration },
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
struct NudgeRecord {
    /// Fingerprint of the work state at the most recent nudge. A nudge
    /// whose fingerprint differs from this means the worker made
    /// progress, so the counter resets.
    fingerprint: String,
    /// Number of consecutive nudges already sent at `fingerprint`.
    #[builder(default)]
    count: u32,
    /// Total nudges ever sent for this execution id, across every
    /// fingerprint seen. Never reset by a fingerprint change — only
    /// `forget` clears it. Compared against [`ABSOLUTE_MAX_NUDGES`].
    #[builder(default)]
    total_count: u32,
    /// When the most recent nudge at `fingerprint` was actually sent
    /// (i.e. the last time `record` returned `Proceed`). Compared
    /// against [`MIN_RENUDGE_INTERVAL`] to debounce rapid identical
    /// Stop→probe→reply→Stop cycles.
    last_nudge_at: Instant,
    /// Timestamp of the earlier delivered nudge at `fingerprint`, if any,
    /// before the most recent `Proceed` overwrote `last_nudge_at`. Restored
    /// when a withdrawn or displaced nudge is handed back so the debounce
    /// window measures from the last nudge that actually stood, rather than
    /// blocking immediate re-delivery after a brief probe turn.
    prior_nudge_at: Option<Instant>,
    /// Hook activity watermark observed when the most recent nudge was issued.
    /// Comparing against the current watermark distinguishes a wedged pane
    /// from a worker that has actively run tools since the nudge was queued.
    activity_watermark_at_nudge: Option<String>,
    /// What became of the nudges that were issued but never arrived.
    #[builder(default)]
    delivery: DeliveryLedger,
}

/// Bookkeeping for nudges that did not reach the worker.
#[derive(Debug, Clone, Default)]
struct DeliveryLedger {
    /// Consecutive nudges whose delivery failed. Reset by
    /// [`NudgeBreaker::delivery_confirmed`]; independent of the fingerprint,
    /// because a pane that cannot be written to says nothing about the work.
    failures: u32,
    /// The newest nudge already handed back through
    /// [`NudgeBreaker::settle_undelivered`]. Its fate is read off a status
    /// that keeps reporting the same answer, so remembering it is what keeps
    /// one undelivered nudge from being un-counted twice.
    settled: Option<String>,
}

/// In-memory `execution_id -> (fingerprint, count)` tracker for the
/// auto-nudge circuit breaker. Thread-safe; cheap to clone-share behind
/// an `Arc`.
#[derive(Debug, Default)]
pub struct NudgeBreaker {
    inner: Mutex<HashMap<String, NudgeRecord>>,
}

impl NudgeBreaker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an intent to nudge `execution_id` whose current work state
    /// is captured by `fingerprint`, capping at `max` consecutive
    /// unproductive nudges. `now` is the caller's current time — callers
    /// pass `Instant::now()` in production; tests pass deterministic,
    /// pre-computed `Instant` values so debounce behaviour is testable
    /// without real sleeps.
    ///
    /// - If the fingerprint differs from the last recorded nudge (the
    ///   worker made progress, or this is the first nudge), reset to a
    ///   single fresh nudge and return `Proceed { count: 1 }` immediately
    ///   — a fingerprint change is real news and is never debounced.
    /// - If the fingerprint matches, fewer than `max` nudges have been
    ///   sent at it, and at least [`MIN_RENUDGE_INTERVAL`] has elapsed
    ///   since the last nudge at this fingerprint, increment and return
    ///   `Proceed { count }`.
    /// - If the fingerprint matches but less than `MIN_RENUDGE_INTERVAL`
    ///   has elapsed since the last nudge at it, return `TooSoon` without
    ///   advancing `count` or `total_count` — this nudge doesn't count
    ///   against either budget, it's simply not sent yet.
    /// - If `max` unproductive nudges have already been sent at this
    ///   fingerprint, return `Trip { count: max }` and do not advance
    ///   the count further.
    ///
    /// With `max = 3` and calls spaced past `MIN_RENUDGE_INTERVAL`, the
    /// sequence of identical-fingerprint calls is `Proceed{1}`,
    /// `Proceed{2}`, `Proceed{3}`, `Trip{3}`, `Trip{3}`, … — three nudges
    /// fire, then the breaker trips and stays tripped. Calls spaced
    /// *closer* than `MIN_RENUDGE_INTERVAL` return `TooSoon` instead of
    /// advancing the sequence at all.
    pub fn record(&self, execution_id: &str, fingerprint: &str, max: u32, now: Instant) -> NudgeDecision {
        let mut guard = self.inner.lock().expect("NudgeBreaker mutex poisoned");
        let entry = guard.entry(execution_id.to_owned()).or_insert_with(|| {
            NudgeRecord::builder()
                .fingerprint(fingerprint)
                .last_nudge_at(now)
                .build()
        });
        if entry.fingerprint != fingerprint {
            // Progress since the last nudge — reset the consecutive-run
            // counter to a fresh cycle. `total_count` is deliberately left
            // untouched: it is the absolute, cross-fingerprint backstop
            // below and must not be resettable by a changing fingerprint.
            // The debounce clock also resets: a genuinely new fingerprint
            // is real news and must never wait out the old fingerprint's
            // interval.
            entry.fingerprint = fingerprint.to_owned();
            entry.count = 0;
            entry.prior_nudge_at = None;
        } else if entry.count > 0 {
            let since_last = now.saturating_duration_since(entry.last_nudge_at);
            if since_last < MIN_RENUDGE_INTERVAL {
                return NudgeDecision::TooSoon { since_last };
            }
        }
        if entry.total_count >= ABSOLUTE_MAX_NUDGES || entry.count >= max {
            NudgeDecision::Trip { count: entry.count }
        } else {
            entry.prior_nudge_at = (entry.count > 0).then_some(entry.last_nudge_at);
            entry.count += 1;
            entry.total_count += 1;
            entry.last_nudge_at = now;
            NudgeDecision::Proceed { count: entry.count }
        }
    }

    /// `(count, total_count)` currently charged to `execution_id`, or `None`
    /// when nothing is tracked. Read-only; for tests and diagnostics.
    pub fn counts(&self, execution_id: &str) -> Option<(u32, u32)> {
        self.inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get(execution_id)
            .map(|r| (r.count, r.total_count))
    }

    /// Drop any tracked state for `execution_id`. Called when the worker
    /// makes real progress (a PR is finalized) so a later, unrelated
    /// nudge cycle starts clean. Idempotent.
    pub fn forget(&self, execution_id: &str) {
        self.inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .remove(execution_id);
    }

    /// Drop tracked state for `execution_id` only when the current
    /// fingerprint is `fingerprint`. Used to retire a produce-a-PR
    /// (`no_pr`) cycle once a PR is staged without wiping a later,
    /// unrelated cycle (for example the run-done declaration backstop).
    /// Idempotent, including when nothing is tracked.
    pub fn forget_if_fingerprint(&self, execution_id: &str, fingerprint: &str) {
        let mut guard = self.inner.lock().expect("NudgeBreaker mutex poisoned");
        if guard
            .get(execution_id)
            .is_some_and(|record| record.fingerprint == fingerprint)
        {
            guard.remove(execution_id);
        }
    }

    /// Zero the consecutive count for `fingerprint` without touching
    /// `total_count` or other fingerprints. A declared wait and a cleared
    /// undeclared-run park both need the declaration-ask debt gone while the
    /// absolute cap stays in place. A no-op when nothing is tracked or the
    /// current fingerprint does not match.
    pub fn reset_fingerprint_count(&self, execution_id: &str, fingerprint: &str) {
        if let Some(entry) = self
            .inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get_mut(execution_id)
            && entry.fingerprint == fingerprint
        {
            entry.count = 0;
        }
    }

    /// Hand back the nudge `nudge_id`, which was charged by [`Self::record`]
    /// but was undelivered, withdrawn, or displaced before its reply completed.
    /// Returns the number of consecutive
    /// delivery failures now on record.
    ///
    /// Always takes the nudge off `count` and `total_count`: a worker cannot
    /// have ignored an undelivered message or a reply the engine cut short. `delivery_failed` says
    /// whether that was a failure to deliver (the write could not be made, or
    /// was made and started no turn) or a deliberate withdrawal (the engine
    /// discarded the nudge before writing it); only a failure is added to the
    /// consecutive-failure run that [`Self::delivery_failures`] reports.
    ///
    /// Idempotent per `nudge_id`, so a caller that reads the same nudge's
    /// fate on every evaluation settles it once. A withdrawal or displacement
    /// restores `last_nudge_at` to the prior timestamp for prompt re-delivery;
    /// a delivery failure retains the attempted timestamp to debounce retries.
    /// A no-op, returning zero, for an execution with no tracked state.
    pub fn settle_undelivered(&self, execution_id: &str, nudge_id: &str, delivery_failed: bool) -> u32 {
        let mut guard = self.inner.lock().expect("NudgeBreaker mutex poisoned");
        let Some(entry) = guard.get_mut(execution_id) else {
            return 0;
        };
        if entry.delivery.settled.as_deref() == Some(nudge_id) {
            return entry.delivery.failures;
        }
        entry.delivery.settled = Some(nudge_id.to_owned());
        entry.count = entry.count.saturating_sub(1);
        entry.total_count = entry.total_count.saturating_sub(1);
        if let Some(prior) = entry.prior_nudge_at.take()
            && !delivery_failed
        {
            entry.last_nudge_at = prior;
        }
        if delivery_failed {
            entry.delivery.failures += 1;
        }
        entry.delivery.failures
    }

    /// Record the hook activity watermark observed when the current nudge was
    /// issued for `execution_id`.
    pub fn note_nudge_activity_watermark(&self, execution_id: &str, watermark: Option<String>) {
        if let Some(entry) = self
            .inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get_mut(execution_id)
        {
            entry.activity_watermark_at_nudge = watermark;
        }
    }

    /// Hook activity watermark recorded when the most recent nudge was issued
    /// for `execution_id`, if any.
    pub fn activity_watermark_at_nudge(&self, execution_id: &str) -> Option<String> {
        self.inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get(execution_id)
            .and_then(|entry| entry.activity_watermark_at_nudge.clone())
    }

    /// A nudge charged by [`Self::record`] was never queued (the turn-boundary
    /// ask found one already pending), so it must not count as a strike.
    /// Unlike [`Self::settle_undelivered`] there is no nudge id to settle and
    /// no delivery failure to record. A no-op for an untracked execution.
    pub fn revert_undelivered(&self, execution_id: &str) {
        if let Some(entry) = self
            .inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get_mut(execution_id)
        {
            entry.count = entry.count.saturating_sub(1);
            entry.total_count = entry.total_count.saturating_sub(1);
        }
    }

    /// The most recent nudge reached the worker: end any run of consecutive
    /// delivery failures. Idempotent, and a no-op for an untracked execution.
    pub fn delivery_confirmed(&self, execution_id: &str) {
        if let Some(entry) = self
            .inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get_mut(execution_id)
        {
            entry.delivery.failures = 0;
        }
    }

    /// How long ago the nudge now charged to `execution_id` was issued, as
    /// of `now`. `None` when nothing is tracked.
    pub fn since_last_nudge(&self, execution_id: &str, now: Instant) -> Option<Duration> {
        self.inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get(execution_id)
            .map(|entry| now.saturating_duration_since(entry.last_nudge_at))
    }

    /// Consecutive nudges whose delivery failed for `execution_id`, zero when
    /// nothing is tracked. Read-only; for tests and diagnostics.
    pub fn delivery_failures(&self, execution_id: &str) -> u32 {
        self.inner
            .lock()
            .expect("NudgeBreaker mutex poisoned")
            .get(execution_id)
            .map_or(0, |entry| entry.delivery.failures)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `n`-th tick of a synthetic clock, spaced comfortably past
    /// `MIN_RENUDGE_INTERVAL` apart. `Instant` arithmetic doesn't require
    /// real time to pass, so tests that aren't specifically about the
    /// debounce window use this to get deterministic, always-safely-spaced
    /// timestamps without sleeping.
    fn tick(n: u32) -> Instant {
        Instant::now() + MIN_RENUDGE_INTERVAL * (n + 1)
    }

    #[test]
    fn first_nudge_proceeds_with_count_one() {
        let breaker = NudgeBreaker::new();
        assert_eq!(
            breaker.record("exec_a", "no_pr", 3, tick(0)),
            NudgeDecision::Proceed { count: 1 },
        );
    }

    #[test]
    fn identical_fingerprint_advances_then_trips_at_cap() {
        // The Worf loop: the same unproductive nudge repeats. Three fire,
        // the fourth and all later attempts trip. Calls are spaced past
        // MIN_RENUDGE_INTERVAL so the debounce guard doesn't mask the
        // count/trip behaviour under test — see `too_soon_*` tests below
        // for the debounce itself.
        let breaker = NudgeBreaker::new();
        let fp = "push_existing:https://github.com/spinyfin/mono/pull/869";
        assert_eq!(
            breaker.record("exec_w", fp, 3, tick(0)),
            NudgeDecision::Proceed { count: 1 }
        );
        assert_eq!(
            breaker.record("exec_w", fp, 3, tick(1)),
            NudgeDecision::Proceed { count: 2 }
        );
        assert_eq!(
            breaker.record("exec_w", fp, 3, tick(2)),
            NudgeDecision::Proceed { count: 3 }
        );
        assert_eq!(
            breaker.record("exec_w", fp, 3, tick(3)),
            NudgeDecision::Trip { count: 3 }
        );
        assert_eq!(
            breaker.record("exec_w", fp, 3, tick(4)),
            NudgeDecision::Trip { count: 3 }
        );
    }

    #[test]
    fn changed_fingerprint_resets_the_count() {
        // Progress (a new commit moves the bound PR head, the PR opens,
        // etc.) changes the fingerprint and gives the worker a fresh
        // budget instead of tripping on stale history.
        let breaker = NudgeBreaker::new();
        breaker.record("exec_b", "no_pr", 3, tick(0));
        breaker.record("exec_b", "no_pr", 3, tick(1));
        assert_eq!(
            breaker.record("exec_b", "stale:https://github.com/x/y/pull/1", 3, tick(2)),
            NudgeDecision::Proceed { count: 1 },
            "a different fingerprint must reset the counter",
        );
    }

    #[test]
    fn absolute_cap_trips_even_when_fingerprint_keeps_changing() {
        // A per-fingerprint cap alone is not a real bound if whatever
        // composes the fingerprint keeps drifting (flapping CI status, a
        // probe that reads a slightly different value each time, etc.) —
        // every call would look like "progress" and the consecutive-run
        // counter would never reach `max`. The absolute, cross-fingerprint
        // ceiling must still trip the breaker after ABSOLUTE_MAX_NUDGES
        // nudges, whatever the fingerprints were.
        let breaker = NudgeBreaker::new();
        // A generous per-fingerprint cap that would never trip on its own
        // for a sequence of all-distinct fingerprints.
        let max = 1000;
        for i in 0..ABSOLUTE_MAX_NUDGES {
            let fp = format!("state:{i}");
            assert_eq!(
                breaker.record("exec_flapping", &fp, max, tick(i)),
                NudgeDecision::Proceed { count: 1 },
                "each distinct fingerprint proceeds as a fresh per-fingerprint cycle",
            );
        }
        let fp = format!("state:{ABSOLUTE_MAX_NUDGES}");
        assert_eq!(
            breaker.record("exec_flapping", &fp, max, tick(ABSOLUTE_MAX_NUDGES)),
            // The fresh fingerprint resets the per-fingerprint `count` to 0
            // before the absolute check runs, so the trip reports count: 0
            // — the absolute ceiling fired independently of it.
            NudgeDecision::Trip { count: 0 },
            "absolute cap must trip the breaker even though the fingerprint never repeated",
        );
    }

    #[test]
    fn cap_of_one_trips_after_a_single_nudge() {
        let breaker = NudgeBreaker::new();
        assert_eq!(
            breaker.record("exec_c", "no_pr", 1, tick(0)),
            NudgeDecision::Proceed { count: 1 }
        );
        assert_eq!(
            breaker.record("exec_c", "no_pr", 1, tick(1)),
            NudgeDecision::Trip { count: 1 }
        );
    }

    #[test]
    fn executions_are_tracked_independently() {
        let breaker = NudgeBreaker::new();
        breaker.record("exec_a", "no_pr", 3, tick(0));
        breaker.record("exec_a", "no_pr", 3, tick(1));
        // A different execution starts its own cycle.
        assert_eq!(
            breaker.record("exec_b", "no_pr", 3, tick(0)),
            NudgeDecision::Proceed { count: 1 },
        );
    }

    #[test]
    fn forget_clears_state_and_allows_a_fresh_cycle() {
        let breaker = NudgeBreaker::new();
        breaker.record("exec_a", "no_pr", 3, tick(0));
        breaker.record("exec_a", "no_pr", 3, tick(1));
        breaker.record("exec_a", "no_pr", 3, tick(2));
        assert_eq!(
            breaker.record("exec_a", "no_pr", 3, tick(3)),
            NudgeDecision::Trip { count: 3 }
        );
        breaker.forget("exec_a");
        assert_eq!(
            breaker.record("exec_a", "no_pr", 3, tick(4)),
            NudgeDecision::Proceed { count: 1 },
            "forget must reset the cycle",
        );
    }

    #[test]
    fn reset_fingerprint_count_clears_consecutive_debt_and_keeps_the_absolute_cap() {
        let breaker = NudgeBreaker::new();
        let fp = "run_done_undeclared:exec_wait";
        breaker.record("exec_wait", fp, 3, tick(0));
        breaker.record("exec_wait", fp, 3, tick(1));
        assert_eq!(breaker.counts("exec_wait"), Some((2, 2)));
        breaker.reset_fingerprint_count("exec_wait", fp);
        assert_eq!(
            breaker.counts("exec_wait"),
            Some((0, 2)),
            "a wait or cleared park must not reset ABSOLUTE_MAX_NUDGES"
        );
        assert_eq!(
            breaker.record("exec_wait", fp, 3, tick(2)),
            NudgeDecision::Proceed { count: 1 }
        );
        assert_eq!(breaker.counts("exec_wait"), Some((1, 3)));
        breaker.reset_fingerprint_count("exec_wait", "some other fingerprint");
        assert_eq!(breaker.counts("exec_wait"), Some((1, 3)));
    }

    #[test]
    fn forget_is_idempotent() {
        let breaker = NudgeBreaker::new();
        breaker.forget("never-tracked");
        breaker.forget("never-tracked");
        assert_eq!(
            breaker.record("never-tracked", "no_pr", 3, tick(0)),
            NudgeDecision::Proceed { count: 1 },
        );
    }

    #[test]
    fn forget_if_fingerprint_clears_only_a_matching_cycle() {
        let breaker = NudgeBreaker::new();
        breaker.record("exec_a", "no_pr", 3, tick(0));
        breaker.record("exec_a", "no_pr", 3, tick(1));
        breaker.forget_if_fingerprint("exec_a", "stale:other");
        assert_eq!(breaker.counts("exec_a"), Some((2, 2)));
        breaker.forget_if_fingerprint("exec_a", "no_pr");
        assert_eq!(breaker.counts("exec_a"), None);
        breaker.forget_if_fingerprint("never-tracked", "no_pr");
        breaker.record("exec_b", "run_done_undeclared:exec_b", 3, tick(0));
        breaker.forget_if_fingerprint("exec_b", "no_pr");
        assert_eq!(breaker.counts("exec_b"), Some((1, 1)));
    }

    // ── Debounce (MIN_RENUDGE_INTERVAL) ──────────────────────────────

    #[test]
    fn identical_fingerprint_within_interval_returns_too_soon() {
        // The 2026-07-14 incident this closes: a worker complies with a
        // probe and stops again within seconds, well inside a single CI /
        // merge-queue polling interval. The breaker must not treat that as
        // a fresh unproductive nudge — there's been no time for any
        // external state to actually change.
        let breaker = NudgeBreaker::new();
        let fp = "nocontribution:https://github.com/spinyfin/mono/pull/1980";
        let t0 = Instant::now();
        assert_eq!(breaker.record("exec_r", fp, 3, t0), NudgeDecision::Proceed { count: 1 },);
        let t1 = t0 + Duration::from_secs(8);
        assert_eq!(
            breaker.record("exec_r", fp, 3, t1),
            NudgeDecision::TooSoon {
                since_last: Duration::from_secs(8)
            },
        );
        let t2 = t1 + Duration::from_secs(9);
        assert_eq!(
            breaker.record("exec_r", fp, 3, t2),
            NudgeDecision::TooSoon {
                since_last: Duration::from_secs(17)
            },
            "still inside the interval measured from the last actual nudge, not the last call",
        );
    }

    #[test]
    fn too_soon_does_not_advance_count_or_total_count() {
        // A rejected (too-soon) call must be free: it cannot consume any
        // of the per-fingerprint or absolute nudge budget, or a burst of
        // rapid Stops would silently exhaust the breaker without a single
        // probe having actually been sent.
        let breaker = NudgeBreaker::new();
        let fp = "no_pr";
        let t0 = Instant::now();
        assert_eq!(breaker.record("exec_r", fp, 3, t0), NudgeDecision::Proceed { count: 1 });
        for i in 1..20 {
            let t = t0 + Duration::from_millis(i);
            assert!(
                matches!(breaker.record("exec_r", fp, 3, t), NudgeDecision::TooSoon { .. }),
                "call {i} inside the debounce window must be suppressed",
            );
        }
        // The budget must be exactly as if only the first call happened.
        let t1 = t0 + MIN_RENUDGE_INTERVAL;
        assert_eq!(
            breaker.record("exec_r", fp, 3, t1),
            NudgeDecision::Proceed { count: 2 },
            "once past the interval, the second real nudge proceeds — the flood above must not \
             have been counted",
        );
    }

    #[test]
    fn nudge_past_the_interval_proceeds_normally() {
        let breaker = NudgeBreaker::new();
        let fp = "no_pr";
        let t0 = Instant::now();
        assert_eq!(breaker.record("exec_r", fp, 3, t0), NudgeDecision::Proceed { count: 1 });
        let t1 = t0 + MIN_RENUDGE_INTERVAL + Duration::from_secs(1);
        assert_eq!(
            breaker.record("exec_r", fp, 3, t1),
            NudgeDecision::Proceed { count: 2 },
            "a call at/after exactly MIN_RENUDGE_INTERVAL must proceed, not debounce",
        );
    }

    #[test]
    fn changed_fingerprint_bypasses_debounce_even_immediately_after() {
        // Real progress must never wait out the old fingerprint's debounce
        // clock — a worker that pushes a new commit a second after being
        // nudged must be recognised as making progress right away.
        let breaker = NudgeBreaker::new();
        let t0 = Instant::now();
        breaker.record("exec_r", "no_pr", 3, t0);
        let t1 = t0 + Duration::from_millis(1);
        assert_eq!(
            breaker.record("exec_r", "stale:https://github.com/x/y/pull/1", 3, t1),
            NudgeDecision::Proceed { count: 1 },
            "a fingerprint change must proceed immediately, not debounce",
        );
    }

    // ── Undelivered nudges ───────────────────────────────────────────

    #[test]
    fn undelivered_nudges_never_exhaust_the_cap() {
        // A nudge the worker was not shown is handed back, so however many
        // fail to arrive, the unproductive-nudge cap is never reached.
        let breaker = NudgeBreaker::new();
        let fp = "no_pr";
        for i in 0..5 {
            assert_eq!(
                breaker.record("exec_undelivered", fp, 3, tick(i)),
                NudgeDecision::Proceed { count: 1 },
                "after the hand-back the next issued nudge is still the first of a fresh cycle",
            );
            breaker.settle_undelivered("exec_undelivered", &format!("probe-{i}"), false);
        }
        assert_eq!(breaker.counts("exec_undelivered"), Some((0, 0)));
        assert_eq!(
            breaker.delivery_failures("exec_undelivered"),
            0,
            "a withdrawn nudge is not a delivery failure",
        );
    }

    #[test]
    fn settling_the_same_nudge_twice_hands_it_back_once() {
        // The nudge's fate is read on every evaluation and keeps reporting
        // the same answer. Un-counting it each time would erase nudges the
        // worker did receive.
        let breaker = NudgeBreaker::new();
        breaker.record("exec_s", "no_pr", 3, tick(0));
        breaker.record("exec_s", "no_pr", 3, tick(1));
        assert_eq!(breaker.settle_undelivered("exec_s", "probe-2", true), 1);
        assert_eq!(breaker.settle_undelivered("exec_s", "probe-2", true), 1);
        assert_eq!(
            breaker.counts("exec_s"),
            Some((1, 1)),
            "only the undelivered nudge comes off; the delivered one stays charged",
        );
    }

    #[test]
    fn delivery_failures_run_until_a_nudge_arrives() {
        let breaker = NudgeBreaker::new();
        for i in 0..3 {
            breaker.record("exec_f", "no_pr", 3, tick(i));
            assert_eq!(
                breaker.settle_undelivered("exec_f", &format!("probe-{i}"), true),
                i + 1,
                "each failed delivery extends the run",
            );
        }
        breaker.record("exec_f", "no_pr", 3, tick(3));
        breaker.delivery_confirmed("exec_f");
        assert_eq!(breaker.delivery_failures("exec_f"), 0, "a delivered nudge ends the run");
        assert_eq!(
            breaker.counts("exec_f"),
            Some((1, 1)),
            "and is the only one charged to the worker",
        );
    }

    #[test]
    fn delivery_failures_survive_a_fingerprint_change() {
        // Work state moving does not make the pane any more writable.
        let breaker = NudgeBreaker::new();
        breaker.record("exec_f", "no_pr", 3, tick(0));
        breaker.settle_undelivered("exec_f", "probe-1", true);
        breaker.record("exec_f", "stale:https://github.com/x/y/pull/1", 3, tick(1));
        assert_eq!(breaker.delivery_failures("exec_f"), 1);
    }

    #[test]
    fn settling_is_a_no_op_for_unknown_executions() {
        let breaker = NudgeBreaker::new();
        assert_eq!(breaker.settle_undelivered("never-tracked", "probe-1", true), 0);
        breaker.delivery_confirmed("never-tracked");
        assert_eq!(
            breaker.record("never-tracked", "no_pr", 3, tick(0)),
            NudgeDecision::Proceed { count: 1 },
        );
    }

    #[test]
    fn too_soon_does_not_reset_or_extend_the_debounce_clock() {
        // A TooSoon call must be a pure no-op on state: it must not shift
        // `last_nudge_at` forward, or a steady drizzle of Stops closer
        // together than the interval could push the next legitimate nudge
        // out indefinitely.
        let breaker = NudgeBreaker::new();
        let fp = "no_pr";
        let t0 = Instant::now();
        breaker.record("exec_r", fp, 3, t0);
        breaker.record("exec_r", fp, 3, t0 + Duration::from_secs(1)); // TooSoon, ignored
        breaker.record("exec_r", fp, 3, t0 + Duration::from_secs(2)); // TooSoon, ignored
        let t_ready = t0 + MIN_RENUDGE_INTERVAL;
        assert_eq!(
            breaker.record("exec_r", fp, 3, t_ready),
            NudgeDecision::Proceed { count: 2 },
            "the debounce clock must still be measured from the original nudge at t0, not from \
             the intervening TooSoon calls",
        );
    }

    #[test]
    fn displaced_nudge_restores_prior_timestamp_so_renudge_is_not_debounced() {
        let breaker = NudgeBreaker::new();
        let fp = "no_pr";
        let t0 = Instant::now();
        assert_eq!(breaker.record("exec_d", fp, 3, t0), NudgeDecision::Proceed { count: 1 });
        let t1 = t0 + MIN_RENUDGE_INTERVAL;
        assert_eq!(breaker.record("exec_d", fp, 3, t1), NudgeDecision::Proceed { count: 2 });
        // Second nudge's reply turn is interrupted by an engine probe 5s later.
        assert_eq!(breaker.settle_undelivered("exec_d", "probe-2", false), 0);
        assert_eq!(breaker.counts("exec_d"), Some((1, 1)));
        // Interrupting probe turn finishes 5s after that — still 10s past `t1`,
        // well past `t0 + MIN_RENUDGE_INTERVAL`. Re-delivery must proceed right
        // away rather than debouncing against the displaced nudge's timestamp.
        assert_eq!(
            breaker.record("exec_d", fp, 3, t1 + Duration::from_secs(10)),
            NudgeDecision::Proceed { count: 2 },
        );
        assert_eq!(breaker.delivery_failures("exec_d"), 0);
    }
    #[test]
    fn failed_delivery_retains_retry_debounce() {
        let breaker = NudgeBreaker::new();
        let t0 = Instant::now();
        breaker.record("exec_failed", "no_pr", 3, t0);
        let t1 = t0 + MIN_RENUDGE_INTERVAL;
        breaker.record("exec_failed", "no_pr", 3, t1);
        assert_eq!(breaker.settle_undelivered("exec_failed", "failed", true), 1);
        assert_eq!(
            breaker.record("exec_failed", "no_pr", 3, t1 + Duration::from_secs(1)),
            NudgeDecision::TooSoon {
                since_last: Duration::from_secs(1)
            }
        );
    }
}
