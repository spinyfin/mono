//! Take finished and inactive coordinator threads off the list, and enforce
//! history retention. Every rule reads an explicit clock.
//!
//! Conversation and background agents count as activity. Request threads
//! resolve on filing. Ongoing efforts additionally follow linked projects,
//! child tasks and chores until their finished result is viewed.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::Result;
use boss_protocol::CoordinatorThreadSummary;
use boss_work_db::{CoordinatorHistoryPurge, CoordinatorThreadFinish, CoordinatorThreadLifecycleFacts, WorkDb};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY_MS: i64 = 24 * HOUR_MS;

/// How long a research result the owner has read stays listed.
const RESEARCH_QUIET_MS: i64 = 15 * MINUTE_MS;
/// Unrelated owner messages that clear a research result the owner has read.
const RESEARCH_UNRELATED_TURNS: u32 = 1;
/// How long a follow-up conversation with nothing running stays listed.
const FOLLOWUP_QUIET_MS: i64 = 2 * HOUR_MS;
/// Unrelated owner messages that clear a follow-up conversation.
const FOLLOWUP_UNRELATED_TURNS: u32 = 2;
/// Default dormancy window for an ongoing effort with no open linked work.
pub const DEFAULT_ONGOING_EFFORT_INACTIVITY_DAYS: i64 = 14;

/// Whether the thread is finished at `now_ms`, and how.
pub fn decide(
    facts: &CoordinatorThreadLifecycleFacts,
    now_ms: i64,
    inactivity_ms: i64,
    ongoing_inactivity_ms: i64,
) -> Option<CoordinatorThreadFinish> {
    if facts.running {
        return None;
    }
    if facts.ongoing_effort {
        return decide_ongoing(facts, now_ms, ongoing_inactivity_ms);
    }
    if now_ms.saturating_sub(facts.active_at) >= inactivity_ms {
        return Some(CoordinatorThreadFinish::Expired);
    }
    if facts.awaiting_owner {
        return None;
    }
    // An agent's result the owner has not replied to follows the research rule;
    // once they write about it, it is a follow-up conversation.
    let (unrelated, quiet_ms) = if facts.reported && !facts.owner_followed_up {
        let read = facts
            .reported_at
            .zip(facts.seen_at)
            .is_some_and(|(reported, seen)| seen >= reported);
        if !read {
            return None;
        }
        (RESEARCH_UNRELATED_TURNS, RESEARCH_QUIET_MS)
    } else {
        (FOLLOWUP_UNRELATED_TURNS, FOLLOWUP_QUIET_MS)
    };
    // Reading the thread also restarts the quiet period.
    let quiet_since = facts.active_at.max(facts.seen_at.unwrap_or(0));
    (facts.unrelated_owner_turns >= unrelated || now_ms.saturating_sub(quiet_since) >= quiet_ms)
        .then_some(CoordinatorThreadFinish::Resolved)
}

/// Ongoing efforts follow their linked work. While any project or task is
/// open they stay active, whatever the clock says. Once all linked work has
/// finished, the result must be viewed before the thread resolves. Unlinked
/// threads use the longer ongoing-effort inactivity window. Finished linked
/// results stay reported until viewed, even beyond that window.
fn decide_ongoing(
    facts: &CoordinatorThreadLifecycleFacts,
    now_ms: i64,
    inactivity_ms: i64,
) -> Option<CoordinatorThreadFinish> {
    if facts.effort_open {
        return facts.reported.then_some(CoordinatorThreadFinish::Reopened);
    }
    if !facts.effort_linked {
        return (now_ms.saturating_sub(facts.active_at) >= inactivity_ms).then_some(CoordinatorThreadFinish::Expired);
    }
    if !facts.reported {
        return Some(CoordinatorThreadFinish::Reported);
    }
    let viewed = facts
        .reported_at
        .zip(facts.seen_at)
        .is_some_and(|(reported, seen)| seen >= reported);
    // A finished result is never expired out from under the owner: it stays
    // until it has been viewed. The dormancy window applies to unlinked
    // efforts, which have no work result to wait for.
    viewed.then_some(CoordinatorThreadFinish::Resolved)
}

/// What one pass is allowed to do.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PassConfig {
    /// `None` leaves every thread as it is.
    inactivity_ms: Option<i64>,
    /// Ongoing-effort dormancy window; only used when thread clearing is on.
    ongoing_inactivity_ms: i64,
    ongoing_enabled: bool,
    /// `None` keeps history forever.
    retention_ms: Option<i64>,
}

impl PassConfig {
    /// `lifecycle_enabled` is the sweep's own kill switch. With threads off no
    /// thread changes, but history, which is kept either way, is still trimmed.
    /// `retention_days` of `0` is perpetual.
    pub fn new(lifecycle_enabled: bool, threads_enabled: bool, inactivity_hours: i64, retention_days: i64) -> Self {
        Self {
            inactivity_ms: (lifecycle_enabled && threads_enabled).then(|| inactivity_hours.saturating_mul(HOUR_MS)),
            ongoing_inactivity_ms: DEFAULT_ONGOING_EFFORT_INACTIVITY_DAYS.saturating_mul(DAY_MS),
            ongoing_enabled: true,
            retention_ms: (lifecycle_enabled && retention_days > 0).then(|| retention_days.saturating_mul(DAY_MS)),
        }
    }

    /// Emergency switch: leave existing effort threads unchanged when off.
    pub fn with_ongoing_efforts_enabled(mut self, enabled: bool) -> Self {
        self.ongoing_enabled = enabled;
        self
    }

    /// Set the ongoing-effort dormancy window in days. Thread clearing still
    /// follows the kill switches passed to [`Self::new`].
    pub fn with_ongoing_effort_inactivity_days(mut self, days: i64) -> Self {
        self.ongoing_inactivity_ms = days.saturating_mul(DAY_MS);
        self
    }
}

/// What one pass changed.
#[derive(Debug, Default)]
pub struct Pass {
    pub finished: Vec<CoordinatorThreadSummary>,
    pub purged: CoordinatorHistoryPurge,
}

pub fn run_pass(db: &WorkDb, now_ms: i64, config: PassConfig) -> Result<Pass> {
    let mut pass = Pass::default();
    if let Some(inactivity_ms) = config.inactivity_ms {
        pass.finished = db.finish_coordinator_threads(now_ms, &|facts| {
            if facts.ongoing_effort && !config.ongoing_enabled {
                return None;
            }
            decide(facts, now_ms, inactivity_ms, config.ongoing_inactivity_ms)
        })?;
    }
    if let Some(retention_ms) = config.retention_ms {
        pass.purged = db.purge_coordinator_history(now_ms.saturating_sub(retention_ms))?;
    }
    Ok(pass)
}

/// Delete the images retention left unreferenced under `root`. A file that is
/// already gone is fine; any other failure leaves it behind and is logged.
pub fn remove_media(root: &Path, names: &[String]) {
    for name in names {
        match std::fs::remove_file(root.join(name)) {
            Err(err) if err.kind() != ErrorKind::NotFound => {
                tracing::warn!(?err, %name, "history retention: image not removed");
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
