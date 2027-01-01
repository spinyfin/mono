//! Feature-flag wire snapshots and remote replica updates.

use super::*;

pub(super) fn experiment_listings_to_wire(server_state: &ServerState) -> Vec<boss_protocol::ExperimentListEntry> {
    server_state
        .feature_flags
        .list_experiments()
        .into_iter()
        .map(boss_engine_runtime::cost_report::outcomes::experiment_list_entry)
        .collect()
}

/// Best-effort replica push so already-running remote workers honour the
/// latest override map at their next PreToolUse. No connected hub is a
/// no-op (local workers already read the engine file).
pub(super) fn push_feature_flag_replicas(server_state: &ServerState) {
    let Some(stream) = server_state.hub_stream() else {
        return;
    };
    let flags = Arc::clone(&server_state.feature_flags);
    boss_task_scope::spawn(async move {
        stream
            .push_feature_flags(move || match flags.snapshot_toml() {
                Ok(snapshot) => Some(snapshot),
                Err(err) => {
                    tracing::warn!(?err, "feature-flags: could not snapshot overrides for remote replicas");
                    None
                }
            })
            .await;
    });
}

/// The value of flag `name` actually in force, given the flag store's value.
/// An unset `route_driver_*` switch is derived from the traffic split, and
/// Bedrock's is gated by its allocation flag, neither of which the store knows.
pub(super) fn effective_flag_value(server_state: &ServerState, name: &str, stored: bool) -> bool {
    if !boss_work_db::is_route_driver_flag(name) {
        return stored;
    }
    match server_state.work_db.route_driver_switches() {
        Ok(switches) => switches.get(name).copied().unwrap_or(stored),
        Err(err) => {
            tracing::warn!(error = %format!("{err:#}"), flag = name, "feature-flags: could not read routing switches");
            stored
        }
    }
}

/// Build the wire-protocol flag list from the live store + capability
/// registry. Extracted so both `ListFeatureFlags` and
/// `RegisterCapabilities` share the same mapping code.
pub(super) fn feature_flags_snapshot_to_wire(server_state: &ServerState) -> Vec<boss_protocol::FeatureFlagSnapshot> {
    server_state
        .feature_flags
        .snapshot_all(Some(&server_state.capability_registry))
        .into_iter()
        .map(|snap| boss_protocol::FeatureFlagSnapshot {
            enabled: effective_flag_value(server_state, &snap.name, snap.enabled),
            name: snap.name,
            description: snap.description,
            category: snap.category,
            default_enabled: snap.default_enabled,
            capability_present: snap.capability_present,
            overridden: snap.overridden,
            state_since_epoch_s: snap.state_since_epoch_s,
            state_since_exact: snap.state_since_exact,
        })
        .collect()
}
