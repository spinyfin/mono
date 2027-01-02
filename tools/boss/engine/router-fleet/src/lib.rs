//! Builds the router's [`FleetSnapshot`](boss_engine_router::FleetSnapshot) from
//! stored engine state and runs the policy for shadow decisions. It never
//! dispatches or probes a provider.

mod prepared;
mod shadow;
mod snapshot;

#[doc(hidden)]
pub use prepared::{DecisionWorkCounts, FinishedIndexWorkCounts, QuotaSampleWorkCounts, with_work_counts};
pub use shadow::PolicyShadowRouter;
pub use snapshot::load_fleet_snapshot;

/// Read the same stored fleet and policy used for shadow decisions.
pub fn load_router_state(
    db: &boss_work_db::WorkDb,
    now_epoch_s: i64,
) -> anyhow::Result<boss_protocol::RouterStateReport> {
    let fleet = load_fleet_snapshot(db, now_epoch_s)?;
    Ok(boss_engine_router::router_state(
        &fleet,
        &boss_engine_router::Policy::default(),
    ))
}
