//! Bedrock activity one poll adds to the limiter's probe window.

use crate::{MAX_ACTIVE_TICK_MS, STORM_STREAK_THRESHOLD};

/// One counted Bedrock response.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Response {
    pub(crate) ts_ms: i64,
    pub(crate) status: u16,
    pub(crate) streak: u32,
}

/// Activity at one occupancy.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Activity {
    pub(crate) occupancy: u32,
    pub(crate) active_ms: u64,
    pub(crate) admitted: u64,
    pub(crate) throttled: u64,
}

impl Activity {
    pub(crate) fn has_data(&self) -> bool {
        self.occupancy > 0 && (self.active_ms > 0 || self.has_requests())
    }

    pub(crate) fn has_requests(&self) -> bool {
        self.admitted > 0 || self.throttled > 0
    }

    /// Activity of a poll whose active time was measured by the clock.
    pub(crate) fn clocked<'a>(
        occupancy: u32,
        active_ms: u64,
        responses: impl IntoIterator<Item = &'a Response>,
    ) -> Self {
        let mut activity = Self {
            occupancy,
            active_ms,
            ..Self::default()
        };
        for response in responses {
            match response.status {
                429 => activity.throttled += 1,
                200..300 => activity.admitted += 1,
                _ => {}
            }
        }
        activity
    }

    /// Activity nobody was clocking, such as while the engine was down,
    /// rebuilt from the responses each run left in its sidecar.
    ///
    /// The time between two responses counts as active, up to
    /// [`MAX_ACTIVE_TICK_MS`]. Time before the first response never counts,
    /// because nothing shows that a turn was in flight. With several runs only
    /// the span they share counts, at that many runs. Responses up to the last
    /// storm-level streak are dropped, as a storm seen live clears the window.
    pub(crate) fn reconstructed(runs: &[Vec<Response>], executing_runs: u32, now_ms: i64) -> Self {
        let occupancy = u32::try_from(runs.len()).unwrap_or(u32::MAX);
        let still_executing = executing_runs >= occupancy;
        let first = |run: &Vec<Response>| run.iter().map(|response| response.ts_ms).min();
        let last = |run: &Vec<Response>| run.iter().map(|response| response.ts_ms).max();
        let Some(from) = runs.iter().filter_map(first).max() else {
            return Self::default();
        };
        let until = if still_executing {
            now_ms
        } else {
            runs.iter().filter_map(last).min().unwrap_or(now_ms)
        };
        let mut shared: Vec<Response> = runs
            .iter()
            .flatten()
            .filter(|response| (from..=until).contains(&response.ts_ms))
            .copied()
            .collect();
        shared.sort_by_key(|response| response.ts_ms);
        if let Some(storm) = shared
            .iter()
            .rposition(|response| response.status == 429 && response.streak >= STORM_STREAK_THRESHOLD)
        {
            shared.drain(..=storm);
        }
        let ends = shared.iter().skip(1).map(|response| response.ts_ms).chain([until]);
        let active_ms = shared
            .iter()
            .zip(ends)
            .map(|(start, end)| end.saturating_sub(start.ts_ms).clamp(0, MAX_ACTIVE_TICK_MS))
            .sum::<i64>();
        Self::clocked(occupancy, u64::try_from(active_ms).unwrap_or(0), &shared)
    }
}
