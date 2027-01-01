//! Builds the router's [`FleetSnapshot`](boss_engine_router::FleetSnapshot) from
//! stored engine state and runs the policy for shadow decisions. It never
//! dispatches or probes a provider.

mod prepared;
mod shadow;
mod snapshot;

pub use shadow::PolicyShadowRouter;
pub use snapshot::load_fleet_snapshot;
