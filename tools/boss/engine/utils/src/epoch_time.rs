//! Single source of truth for reading the current wall-clock time as a
//! Unix epoch offset.
//!
//! The engine reads "now as epoch seconds/millis" in dozens of places
//! (sweeps, dispatch, audit, metrics, …). Historically each site
//! reimplemented the same `SystemTime::now().duration_since(UNIX_EPOCH)`
//! incantation, which drifted in return type and error handling. These
//! helpers consolidate that computation with a consistent fallback: on a
//! pre-epoch clock (`duration_since` error) they return `0` rather than
//! panicking, matching what almost every call site already did.
//!
//! Tests that exercise retry eligibility inject a thread-local seconds
//! value through [`NowGuard`] and advance it explicitly, so they do not
//! wait on the real epoch.

use std::cell::Cell;
use std::time::{SystemTime, UNIX_EPOCH};

thread_local! {
    static NOW_SECS: Cell<Option<(i64, i64)>> = const { Cell::new(None) };
}

fn wall_epoch_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Current time as whole seconds since the Unix epoch.
///
/// Uses a thread-local override when a [`NowGuard`] is live on this
/// thread; otherwise the wall clock. Falls back to `0` if the system
/// clock is set before the epoch.
pub fn now_epoch_secs() -> i64 {
    NOW_SECS
        .with(|cell| {
            let (now, step) = cell.get()?;
            if step != 0 {
                cell.set(Some((now.saturating_add(step), step)));
            }
            Some(now)
        })
        .unwrap_or_else(wall_epoch_secs)
}

/// Holds a thread-local epoch-seconds override for the current thread.
///
/// Drop restores the previous override (or the wall clock). Safe for
/// current-thread tokio tests that never hop threads for the eligibility
/// reads they inject.
pub struct NowGuard {
    previous: Option<(i64, i64)>,
}

impl NowGuard {
    /// Pin [`now_epoch_secs`] to `now` on this thread until the guard drops.
    pub fn set(now: i64) -> Self {
        Self::set_with_step(now, 0)
    }

    /// Pin [`now_epoch_secs`] to `now` and advance it by `step` seconds on
    /// every read until the guard drops.
    pub fn set_advancing(now: i64, step: i64) -> Self {
        Self::set_with_step(now, step)
    }

    fn set_with_step(now: i64, step: i64) -> Self {
        let previous = NOW_SECS.with(|cell| {
            let previous = cell.get();
            cell.set(Some((now, step)));
            previous
        });
        Self { previous }
    }

    /// Advance the pinned clock to `now`.
    pub fn set_to(&self, now: i64) {
        NOW_SECS.with(|cell| {
            let step = cell.get().map_or(0, |(_, step)| step);
            cell.set(Some((now, step)));
        });
    }
}

impl Drop for NowGuard {
    fn drop(&mut self) {
        NOW_SECS.with(|cell| cell.set(self.previous));
    }
}

/// Current wall-clock time as whole milliseconds since the Unix epoch.
///
/// Falls back to `0` if the system clock is set before the epoch.
pub fn now_epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

/// Current wall-clock time as whole nanoseconds since the Unix epoch.
///
/// Falls back to `0` if the system clock is set before the epoch.
pub fn now_epoch_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

/// "in about 3 hours", "in about 5 minutes", or "now" for a moment that has
/// arrived. User-facing text never carries a raw timestamp.
pub fn due_phrase(epoch_s: i64, now_epoch_secs: i64) -> String {
    let secs = epoch_s.saturating_sub(now_epoch_secs);
    let plural = |n: i64, unit: &str| format!("in about {n} {unit}{}", if n == 1 { "" } else { "s" });
    match secs {
        ..=0 => "now".to_owned(),
        1..=59 => "in under a minute".to_owned(),
        60..=5399 => plural((secs + 30) / 60, "minute"),
        _ => plural((secs + 1800) / 3600, "hour"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn now_guard_pins_and_restores_epoch_seconds() {
        let wall = wall_epoch_secs();
        {
            let guard = NowGuard::set(1_700_000_000);
            assert_eq!(now_epoch_secs(), 1_700_000_000);
            guard.set_to(1_700_000_042);
            assert_eq!(now_epoch_secs(), 1_700_000_042);
        }
        let restored = now_epoch_secs();
        assert!(restored >= wall, "{restored} {wall}");
        assert!(restored < wall + 5, "{restored} {wall}");
    }

    #[test]
    fn now_guard_advancing_steps_on_each_read_and_restores_on_drop() {
        let wall = wall_epoch_secs();
        {
            let guard = NowGuard::set_advancing(1_700_000_000, 1);
            assert_eq!(now_epoch_secs(), 1_700_000_000);
            assert_eq!(now_epoch_secs(), 1_700_000_001);
            guard.set_to(1_700_000_010);
            assert_eq!(now_epoch_secs(), 1_700_000_010);
            assert_eq!(now_epoch_secs(), 1_700_000_011);
        }
        let restored = now_epoch_secs();
        assert!(restored >= wall, "{restored} {wall}");
        assert!(restored < wall + 5, "{restored} {wall}");
    }
}
