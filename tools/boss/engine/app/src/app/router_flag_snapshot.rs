//! Push router flags into storage, which holds no flag store of its own.

use super::super::*;

pub(in super::super) fn push_router_flags(
    work_db: &boss_work_db::WorkDb,
    feature_flags: &boss_feature_flags::FeatureFlagsStore,
) -> anyhow::Result<()> {
    let flags = feature_flags.snapshot_all(None);
    work_db.set_router_flags(flags.iter().map(|flag| (flag.name.as_str(), flag.enabled)))
}
