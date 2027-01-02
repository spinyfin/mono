//! The one rule for a run that a provider keeps refusing for a rate limit.
//!
//! A run is *stalled* from the first refusal since its last completed tool
//! call. Only a completed tool call restarts that clock: a resumed or prompted
//! turn that is refused again does not. After [`STALL_SECS`], or at once when
//! the provider asks for a longer wait than that, the run is due to move to
//! another provider, and the refusing provider is excluded for its work item.
//!
//! This crate holds the values and the decisions. Persistence and choosing the
//! other provider belong to the work database.

use serde::{Deserialize, Serialize};

pub mod flags;

/// How long a refused run may go without a completed tool call before it moves.
pub const STALL_SECS: i64 = 10 * 60;

/// The shortest time a refusing provider is kept off the work it was refused
/// for. Providers often give no reset time, or one far shorter than the limit.
pub const MIN_EXCLUSION_SECS: i64 = 60 * 60;

/// Metadata key of a run's [`StallRecord`].
pub fn stall_key(execution_id: &str) -> String {
    format!("provider_stall.{execution_id}")
}

/// Metadata key of a work item's [`Exclusions`].
pub fn exclusion_key(work_item_id: &str) -> String {
    format!("provider_move_exclusion.{work_item_id}")
}

/// A refused run that has not completed a tool call since.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StallRecord {
    pub driver: String,
    /// Epoch seconds of the first refusal since the last completed tool call.
    pub first_refusal_at: i64,
    /// End of the last tool call completed before that refusal.
    pub tool_ended_at: Option<String>,
    /// The last thing heard from the provider was a refusal.
    pub waiting: bool,
    /// The provider asked for a longer wait than [`STALL_SECS`].
    pub long_hint: bool,
}

/// One refusal, as seen by whoever handles it.
#[derive(Debug, Clone, Copy)]
pub struct Refusal<'a> {
    pub driver: &'a str,
    /// End of the run's last completed tool call, when it is known.
    pub tool_ended_at: Option<&'a str>,
    /// How long the provider asked to wait.
    pub retry_after_secs: Option<u64>,
    pub now: i64,
}

impl StallRecord {
    /// The record after `refusal`, continuing `previous` when the same provider
    /// is still refusing and no tool call completed in between.
    pub fn refused(previous: Option<Self>, refusal: Refusal<'_>) -> Self {
        let long_hint = refusal
            .retry_after_secs
            .is_some_and(|secs| secs > STALL_SECS.unsigned_abs());
        match previous {
            Some(record) if record.driver == refusal.driver && !record.progressed(refusal.tool_ended_at) => Self {
                waiting: true,
                long_hint: record.long_hint || long_hint,
                ..record
            },
            _ => Self {
                driver: refusal.driver.to_owned(),
                first_refusal_at: refusal.now,
                tool_ended_at: refusal.tool_ended_at.map(str::to_owned),
                waiting: true,
                long_hint,
            },
        }
    }

    /// Whether a tool call completed since the record was started. An unknown
    /// end time (an engine restart forgets it) is never progress.
    pub fn progressed(&self, tool_ended_at: Option<&str>) -> bool {
        tool_ended_at.is_some_and(|ended| self.tool_ended_at.as_deref() != Some(ended))
    }

    /// Whether the run should leave its provider now.
    pub fn due(&self, now: i64) -> bool {
        self.long_hint || now.saturating_sub(self.first_refusal_at) >= STALL_SECS
    }

    /// The record for the run that continues this one. It keeps the clock, and
    /// its first completed tool call counts as progress.
    pub fn carried(self) -> Self {
        Self {
            tool_ended_at: None,
            waiting: false,
            ..self
        }
    }

    /// Whether a suspected-hang prompt would only start another refused turn.
    pub fn holds_hang_prompt(&self, tool_running: bool, tool_ended_at: Option<&str>) -> bool {
        self.waiting && !tool_running && !self.progressed(tool_ended_at)
    }
}

/// A provider kept off a work item until `until`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderExclusion {
    pub driver: String,
    pub until: i64,
}

/// The providers kept off one work item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exclusions(Vec<ProviderExclusion>);

impl Exclusions {
    /// Keep `driver` off until its reported reset, and at least
    /// [`MIN_EXCLUSION_SECS`]. Expired entries are dropped.
    pub fn exclude(&mut self, driver: &str, reported_wait_secs: Option<u64>, now: i64) {
        let wait = reported_wait_secs
            .and_then(|secs| i64::try_from(secs).ok())
            .unwrap_or(0)
            .max(MIN_EXCLUSION_SECS);
        let mut until = now.saturating_add(wait);
        self.0.retain(|entry| {
            if entry.driver == driver {
                until = until.max(entry.until);
                return false;
            }
            entry.until > now
        });
        self.0.push(ProviderExclusion {
            driver: driver.to_owned(),
            until,
        });
    }

    pub fn excludes(&self, driver: &str, now: i64) -> bool {
        self.0.iter().any(|entry| entry.driver == driver && entry.until > now)
    }

    pub fn excluded_until(&self, driver: &str, now: i64) -> Option<i64> {
        self.0
            .iter()
            .filter(|entry| entry.driver == driver && entry.until > now)
            .map(|entry| entry.until)
            .max()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal<'a>(driver: &'a str, tool_ended_at: Option<&'static str>, now: i64) -> Refusal<'a> {
        Refusal {
            driver,
            tool_ended_at,
            retry_after_secs: None,
            now,
        }
    }

    #[test]
    fn repeated_refusals_keep_the_first_time_and_become_due_at_ten_minutes() {
        let mut record = StallRecord::refused(None, refusal("kiro", Some("t1"), 1_000));
        for now in [1_300, 1_599] {
            record = StallRecord::refused(Some(record), refusal("kiro", Some("t1"), now));
            assert!(!record.due(now));
        }
        assert_eq!(record.first_refusal_at, 1_000);
        assert!(record.due(1_600));
    }

    #[test]
    fn only_a_newly_completed_tool_call_restarts_the_clock() {
        let record = StallRecord::refused(None, refusal("kiro", Some("t1"), 1_000));
        assert!(!record.progressed(Some("t1")));
        assert!(!record.progressed(None));
        assert!(record.progressed(Some("t2")));
        let restarted = StallRecord::refused(Some(record), refusal("kiro", Some("t2"), 1_500));
        assert_eq!(restarted.first_refusal_at, 1_500);
    }

    #[test]
    fn a_different_provider_starts_a_new_clock() {
        let record = StallRecord::refused(None, refusal("kiro", None, 1_000));
        let other = StallRecord::refused(Some(record), refusal("codex", None, 1_500));
        assert_eq!(other.first_refusal_at, 1_500);
    }

    #[test]
    fn a_hint_longer_than_ten_minutes_is_due_at_once() {
        let mut hinted = refusal("kiro", None, 1_000);
        hinted.retry_after_secs = Some(3_600);
        assert!(StallRecord::refused(None, hinted).due(1_000));
        hinted.retry_after_secs = Some(600);
        assert!(!StallRecord::refused(None, hinted).due(1_000));
    }

    #[test]
    fn a_carried_record_keeps_the_clock_and_sees_the_successors_first_tool_call() {
        let carried = StallRecord::refused(None, refusal("bedrock", Some("t1"), 1_000)).carried();
        assert_eq!(carried.first_refusal_at, 1_000);
        assert!(!carried.waiting);
        assert!(carried.progressed(Some("t1")));
    }

    #[test]
    fn the_hang_prompt_is_held_only_while_the_run_waits_on_the_provider() {
        let record = StallRecord::refused(None, refusal("kiro", Some("t1"), 1_000));
        assert!(record.holds_hang_prompt(false, Some("t1")));
        assert!(!record.holds_hang_prompt(true, Some("t1")));
        assert!(!record.holds_hang_prompt(false, Some("t2")));
        assert!(!record.carried().holds_hang_prompt(false, None));
    }

    #[test]
    fn exclusions_last_at_least_an_hour_or_until_the_reported_reset() {
        let mut exclusions = Exclusions::default();
        exclusions.exclude("kiro", Some(30), 1_000);
        assert!(exclusions.excludes("kiro", 1_000 + MIN_EXCLUSION_SECS - 1));
        assert!(!exclusions.excludes("kiro", 1_000 + MIN_EXCLUSION_SECS));
        exclusions.exclude("codex", Some(7_200), 1_000);
        exclusions.exclude("codex", None, 1_000);
        assert!(exclusions.excludes("codex", 1_000 + 7_199));
        assert!(!exclusions.excludes("claude", 1_000));
    }
}
