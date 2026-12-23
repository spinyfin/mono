//! Builds the router's [`FleetSnapshot`](boss_engine_router::FleetSnapshot) from
//! stored engine state. Reads only; it does not route, dispatch, or probe a
//! provider.

mod snapshot;

pub use snapshot::load_fleet_snapshot;
