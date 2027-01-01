//! Push router flags into storage, which holds no flag store of its own.

use boss_work_db::is_route_driver_flag;

pub(in super::super) fn push_router_flags(
    work_db: &boss_work_db::WorkDb,
    feature_flags: &boss_feature_flags::FeatureFlagsStore,
) -> anyhow::Result<()> {
    let flags = feature_flags.snapshot_all(None);
    // Storage derives an unset route-driver switch from the traffic split, so
    // send only the ones the owner has set.
    work_db.set_router_flags(
        flags
            .iter()
            .filter(|flag| flag.overridden || !is_route_driver_flag(&flag.name))
            .map(|flag| (flag.name.as_str(), flag.enabled)),
    )
}
