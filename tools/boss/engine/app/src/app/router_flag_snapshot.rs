//! Push router flags into storage, which holds no flag store of its own.

use std::collections::BTreeMap;

use boss_work_db::{is_route_driver_flag, propose_route_driver_switches};

pub(in super::super) fn push_router_flags(
    work_db: &boss_work_db::WorkDb,
    feature_flags: &boss_feature_flags::FeatureFlagsStore,
) -> anyhow::Result<()> {
    let flags = feature_flags.snapshot_all(None);

    // A route-driver switch is the owner's off control. Until the owner sets
    // it, it is derived from the current split rather than persisted as an
    // override, so calibration edits to the split stay visible. Record only
    // the explicit settings; the adapter re-derives the rest.
    let explicit: BTreeMap<String, bool> = flags
        .iter()
        .filter(|flag| is_route_driver_flag(&flag.name) && flag.overridden)
        .map(|flag| (flag.name.clone(), flag.enabled))
        .collect();
    let split = work_db.get_driver_traffic_split().unwrap_or_else(|err| {
        tracing::warn!(error = %format!("{err:#}"), "router flags: invalid traffic split; deriving from the default");
        Default::default()
    });
    let bedrock_allocation = feature_flags.is_enabled(boss_feature_flags::BEDROCK_TRAFFIC_ALLOCATION_FLAG);
    let proposed = propose_route_driver_switches(&split, bedrock_allocation, |flag| explicit.get(flag).copied());

    let merged = flags.iter().map(|flag| {
        let enabled = proposed.get(&flag.name).copied().unwrap_or(flag.enabled);
        (flag.name.as_str(), enabled)
    });
    work_db.set_router_flags_with_explicit(merged, explicit.keys().map(String::as_str))
}
