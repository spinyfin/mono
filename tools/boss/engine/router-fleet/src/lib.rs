//! Projects `work-db`'s per-driver concurrency limiters into the router's
//! [`FleetSnapshot`]. It reads state only and does not route or dispatch.

use anyhow::Result;
use boss_engine_router::{ConcurrencyCap, FleetSnapshot};
use boss_protocol::{DRIVER_SLUG_BEDROCK, DRIVER_SLUG_KIRO};
use boss_work_db::{CONCURRENCY_RECHECK_SECS, WorkDb};

/// Set [`DriverState::concurrency`](boss_engine_router::DriverState) for the
/// limited drivers already present in `fleet`; an absent driver stays absent,
/// which the router treats as unavailable.
pub fn project_concurrency(db: &WorkDb, fleet: &mut FleetSnapshot, now_epoch_s: i64) -> Result<()> {
    if let Some(state) = fleet.drivers.get_mut(DRIVER_SLUG_KIRO) {
        state.concurrency = db
            .kiro_concurrency_status()?
            .map(|kiro| cap("Kiro", kiro.limit, kiro.occupancy, Some(kiro.last_signal), now_epoch_s));
    }
    if let Some(state) = fleet.drivers.get_mut(DRIVER_SLUG_BEDROCK) {
        state.concurrency = if db.bedrock_concurrency_cap_enabled()? {
            let bedrock = db.bedrock_concurrency_status()?;
            Some(cap(
                "Bedrock",
                bedrock.limit,
                bedrock.occupancy,
                bedrock.last_signal,
                now_epoch_s,
            ))
        } else {
            None
        };
    }
    Ok(())
}

fn cap(label: &str, limit: u32, occupancy: u32, signal: Option<String>, now_epoch_s: i64) -> ConcurrencyCap {
    let mut cap = ConcurrencyCap {
        limit,
        occupancy,
        next_eligible_at: None,
        reason: None,
    };
    if cap.at_limit() {
        cap.next_eligible_at = Some(now_epoch_s.saturating_add(CONCURRENCY_RECHECK_SECS));
        let base = format!("{label} concurrency cap reached ({occupancy}/{limit})");
        cap.reason = Some(match signal.filter(|signal| !signal.is_empty()) {
            Some(signal) => format!("{base}: {signal}"),
            None => base,
        });
    }
    cap
}
