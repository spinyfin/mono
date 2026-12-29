//! Sweep adapter for the host ledger's conservative idle observation.
use crate::work::{ObservedHostIdle, WorkDb};
use boss_host_suspension::HostClock;

pub(super) fn read(
    db: &WorkDb,
    clock: Option<&dyn HostClock>,
    execution_id: &str,
    activity_at: &str,
    now: i64,
) -> ObservedHostIdle {
    let Some(since) = boss_engine_utils::iso8601::parse_iso8601_to_epoch(activity_at) else {
        tracing::warn!(
            execution_id,
            activity_at,
            "stale-worker sweep: invalid activity timestamp; idle unknown"
        );
        return ObservedHostIdle {
            wake_grace: true,
            ..Default::default()
        };
    };
    let Some(clock) = clock else {
        let wall = now.saturating_sub(since).max(0);
        return ObservedHostIdle {
            wall_idle_secs: wall,
            awake_idle_secs: wall,
            ..Default::default()
        };
    };
    match db.observed_host_idle_since(since.saturating_mul(1000), clock) {
        Ok(idle) => {
            if idle.unknown_ms > 0 {
                tracing::warn!(
                    execution_id,
                    unknown_ms = idle.unknown_ms,
                    awake_idle_secs = idle.awake_idle_secs,
                    "stale-worker sweep: unobserved timing excluded from idle"
                );
            }
            idle
        }
        Err(error) => {
            tracing::warn!(execution_id, %error, "stale-worker sweep: timing unavailable; idle unknown");
            ObservedHostIdle {
                wake_grace: true,
                ..Default::default()
            }
        }
    }
}

// Adapt the existing pure classifier without changing the persisted activity
// timestamp: only observed awake seconds advance this comparison clock. This
// value is never used for audit/event timestamps.
pub(super) fn classification_epoch(activity_at: &str, idle: &ObservedHostIdle) -> i64 {
    let since = boss_engine_utils::iso8601::parse_iso8601_to_epoch(activity_at).unwrap_or(0);
    since.saturating_add(if idle.wake_grace { 0 } else { idle.awake_idle_secs })
}

/// Wake grace, a timing error (also reported as `wake_grace`), or an awake
/// total that has not yet cleared `threshold_secs` is not a health verdict.
pub(super) fn defers_verdict(idle: &ObservedHostIdle, threshold_secs: i64) -> bool {
    idle.wake_grace || idle.awake_idle_secs <= threshold_secs
}
