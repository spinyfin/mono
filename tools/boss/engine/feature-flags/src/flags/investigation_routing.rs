/// Historical key of the investigation-routing experiment, adopted on
/// 2026-12-23. The treatment is now the driver's permanent design and
/// investigation routing, with no flags or lane; recorded arms still read
/// through `boss cost experiment investigation_routing`.
pub const INVESTIGATION_ROUTING_EXPERIMENT: &str = "investigation_routing";

/// Historical split companion of [`INVESTIGATION_ROUTING_EXPERIMENT`].
/// Stale persisted entries are ignored.
pub const INVESTIGATION_ROUTING_AB_SPLIT_FLAG: &str = "investigation_routing_ab_split";
