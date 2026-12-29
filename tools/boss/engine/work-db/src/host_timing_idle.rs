//! Conservative idle accounting over the existing ledger, including an
//! unpersisted tail read from the same host clock provider.
use boss_host_suspension::{HostClock, LOCAL_HOST_ID, bounded_suspension_overlap};

use super::*;

/// One minute lets resumed worker processes and their event transports run
/// before an idle stop. Brackets do not locate the wake edge, so grace starts
/// at the end of the bracket that first observes suspension.
pub const STALE_WORKER_WAKE_GRACE_SECS: i64 = 60;

#[derive(Debug, Clone, Copy, Default)]
pub struct ObservedHostIdle {
    pub wall_idle_secs: i64,
    pub awake_idle_secs: i64,
    pub unknown_ms: u64,
    pub wake_grace: bool,
}

impl WorkDb {
    /// Unknown intervals contribute no idle time. Read the newest bounded
    /// history so an old gap or a query cap cannot permanently exempt a run.
    /// The caller must read again immediately before a destructive decision.
    pub fn observed_host_idle_since(&self, since_ms: i64, clock: &dyn HostClock) -> Result<ObservedHostIdle> {
        // The shared monitor may persist this reading. Sample before opening
        // a read transaction so it can acquire its database connection.
        let now = clock.sample()?;
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let session = load_latest_session(&tx, LOCAL_HOST_ID)?;
        let end = now.wall_unix_ms;
        let start = since_ms.min(end.saturating_sub(STALE_WORKER_WAKE_GRACE_SECS * 1000));
        let mut stmt = tx.prepare_cached(&format!(
            "SELECT {BRACKET_COLUMNS} FROM host_suspension_brackets
             WHERE host_id = ?1 AND window_end_wall_unix_ms >= ?2
               AND window_start_wall_unix_ms <= ?3
             ORDER BY window_start_wall_unix_ms DESC, window_end_wall_unix_ms DESC, id DESC LIMIT ?4"
        ))?;
        let stored = stmt
            .query_map(
                params![LOCAL_HOST_ID, start, end, HOST_TIMING_WINDOW_QUERY_MAX],
                map_bracket,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut measured = Vec::new();
        let mut valid_since = since_ms;
        for bracket in stored.iter().rev() {
            if let Some(b) = &bracket.measured
                && b.epoch_discontinuity.is_none()
            {
                measured.push(b.clone());
                continue;
            }
            // Wall timestamps cannot safely map across a clock step. Start
            // counting again after it, rather than poisoning all future time.
            valid_since = valid_since.max(bracket.start_wall_unix_ms.max(bracket.end_wall_unix_ms));
        }
        if let Some(session) = session {
            let anchor = recovery_anchor_sample(&session);
            match evaluate_bracket(&anchor, &now, &BracketConfig::default()) {
                BracketOutcome::Measured(b) if b.epoch_discontinuity.is_none() => measured.push(b),
                _ => valid_since = end,
            }
        }
        measured.sort_by_key(|b| (b.start_wall_unix_ms, b.end_wall_unix_ms));
        let mut previous_end = i64::MIN;
        for bracket in &measured {
            if bracket.start_wall_unix_ms < previous_end {
                // Conflicting/overlapping history is not evidence of idle.
                // Later disjoint brackets still accumulate normally.
                valid_since = valid_since.max(previous_end.max(bracket.end_wall_unix_ms));
            }
            previous_end = previous_end.max(bracket.end_wall_unix_ms);
        }
        let wake_grace = measured.iter().any(|b| {
            b.suspended_min_ns >= 1_000_000
                && end.saturating_sub(b.end_wall_unix_ms) < STALE_WORKER_WAKE_GRACE_SECS * 1000
        });
        measured.retain(|b| b.end_wall_unix_ms > valid_since);
        let overlap = bounded_suspension_overlap(LOCAL_HOST_ID, valid_since.min(end), end, &measured, 0);
        let span = end.saturating_sub(since_ms).max(0) as u64;
        let placement_uncertainty = measured
            .iter()
            .filter(|b| b.end_wall_unix_ms > valid_since && b.start_wall_unix_ms < end)
            .map(SampleBracket::epoch_skew_abs_ms)
            .fold(0u64, u64::saturating_add);
        let awake = overlap
            .covered_ms
            .saturating_sub(overlap.suspended_max_ms)
            .saturating_sub(placement_uncertainty);
        Ok(ObservedHostIdle {
            wall_idle_secs: (span / 1000) as i64,
            awake_idle_secs: (awake / 1000) as i64,
            unknown_ms: span.saturating_sub(overlap.covered_ms),
            wake_grace,
        })
    }
}

#[cfg(test)]
#[path = "host_timing_idle_tests.rs"]
mod tests;
