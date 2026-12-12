//! The context shape of coordinator usage: peak prompt size, compactions and
//! inbound-message turns, folded from hourly slices.
//!
//! These are *additional* figures beside the token measurement; nothing here
//! feeds `coordinator_measure`, so a window total still equals the sum of its
//! parts. The reduction follows the worker definitions: the peak is the
//! largest prompt any call sent and is unknown as soon as one call's size is
//! unknown, because the unseen call could be the largest; counts are sums and
//! are unknown as soon as one slice predates the count. Unknown is `None`,
//! never zero.
//!
//! A slice that made no call (an event-only slice, which carries one
//! compaction or one inbound turn and nothing else) says nothing about the
//! peak. Explicit journal context readings also participate even when their
//! bucket has no completed result. Token measurement and coverage skip
//! event-only slices so they do not count as an
//! unmeasured run.

use std::collections::BTreeSet;

use boss_protocol::{CoordinatorContextSummary, CoordinatorDayUsage};

use crate::classify::RunFacts;
use crate::record::UsageRunRecord;

const SECONDS_PER_DAY: i64 = 86_400;

/// One figure that is a sum, unknown if any member is.
#[derive(Debug, Default)]
struct KnownSum {
    total: i64,
    unknown: bool,
    seen: bool,
}

impl KnownSum {
    fn add(&mut self, value: Option<i64>) {
        self.seen = true;
        match value {
            Some(value) => self.total = self.total.saturating_add(value),
            None => self.unknown = true,
        }
    }

    fn finish(&self) -> Option<i64> {
        (self.seen && !self.unknown).then_some(self.total)
    }
}

#[derive(Debug, Default)]
struct ContextFold {
    peak: Option<i64>,
    peak_unknown: bool,
    compactions: KnownSum,
    inbound_turns: KnownSum,
    arms: Option<String>,
}

impl ContextFold {
    fn add(&mut self, rec: &UsageRunRecord) {
        if rec.rounds.unwrap_or(0) > 0 || rec.peak_context_tokens.is_some() {
            match rec.peak_context_tokens {
                // Subagent calls only: no coordinator prompt to measure.
                Some(0) => {}
                Some(peak) => self.peak = Some(self.peak.map_or(peak, |held| held.max(peak))),
                None => self.peak_unknown = true,
            }
        }
        self.compactions.add(rec.compactions);
        self.inbound_turns.add(rec.inbound_turns);
        if self.arms.is_none() {
            self.arms.clone_from(&rec.experiment_arms);
        }
    }

    fn peak(&self) -> Option<i64> {
        if self.peak_unknown { None } else { self.peak }
    }
}

fn coordinator_runs_of<'a, 'b>(
    runs: &'b [&'a RunFacts<'a>],
    kind: &'a str,
) -> impl Iterator<Item = &'a UsageRunRecord> + 'b {
    runs.iter()
        .map(|facts| facts.rec)
        .filter(move |rec| rec.execution_kind == kind)
}

/// The summary over every interactive coordinator slice in `runs`, or `None`
/// when there is none.
pub(crate) fn coordinator_context(runs: &[&RunFacts<'_>]) -> Option<CoordinatorContextSummary> {
    coordinator_context_for(runs, boss_protocol::COORDINATOR_USAGE_KIND)
}

/// The summary over every background coordinator slice in `runs`, or `None`
/// when there is none.
pub(crate) fn bg_coordinator_context(runs: &[&RunFacts<'_>]) -> Option<CoordinatorContextSummary> {
    coordinator_context_for(runs, boss_protocol::BG_COORDINATOR_USAGE_KIND)
}

pub(crate) fn coordinator_context_for(runs: &[&RunFacts<'_>], kind: &str) -> Option<CoordinatorContextSummary> {
    let mut fold = ContextFold::default();
    let mut sessions = BTreeSet::new();
    for rec in coordinator_runs_of(runs, kind) {
        sessions.insert(rec.execution_id.as_str());
        fold.add(rec);
    }
    (!sessions.is_empty()).then(|| CoordinatorContextSummary {
        peak_context_tokens: fold.peak(),
        compactions: fold.compactions.finish(),
        inbound_turns: fold.inbound_turns.finish(),
        sessions: u32::try_from(sessions.len()).unwrap_or(u32::MAX),
    })
}

/// One entry per UTC day of one coordinator session's slices, oldest first.
pub(crate) fn coordinator_days(members: &[&RunFacts<'_>]) -> Vec<CoordinatorDayUsage> {
    let mut days: std::collections::BTreeMap<i64, ContextFold> = std::collections::BTreeMap::new();
    for rec in members
        .iter()
        .map(|facts| facts.rec)
        .filter(|rec| boss_protocol::is_coordinator_usage_kind(&rec.execution_kind))
    {
        let day = rec.run_created_at_epoch_s.div_euclid(SECONDS_PER_DAY) * SECONDS_PER_DAY;
        days.entry(day).or_default().add(rec);
    }
    days.into_iter()
        .map(|(day_start_epoch_s, fold)| CoordinatorDayUsage {
            day_start_epoch_s,
            peak_context_tokens: fold.peak(),
            compactions: fold.compactions.finish(),
            inbound_turns: fold.inbound_turns.finish(),
            experiment_arms: fold.arms,
        })
        .collect()
}
