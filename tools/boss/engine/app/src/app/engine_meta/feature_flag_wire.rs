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

/// Build the wire-protocol flag list from the live store + capability
/// registry. Extracted so both `ListFeatureFlags` and
/// `RegisterCapabilities` share the same mapping code.
pub(super) fn feature_flags_snapshot_to_wire(server_state: &ServerState) -> Vec<boss_protocol::FeatureFlagSnapshot> {
    let typed_kill_switches: std::collections::HashSet<&str> = crate::flags::ENGINE_TYPED_KILL_SWITCHES
        .iter()
        .map(|kill_switch| kill_switch.name)
        .collect();
    server_state
        .feature_flags
        .snapshot_all(Some(&server_state.capability_registry))
        .into_iter()
        .map(|snap| boss_protocol::FeatureFlagSnapshot {
            kill_switch: boss_feature_flags::is_legacy_kill_switch(&snap.name)
                || typed_kill_switches.contains(snap.name.as_str()),
            name: snap.name,
            description: snap.description,
            category: snap.category,
            default_enabled: snap.default_enabled,
            enabled: snap.enabled,
            capability_present: snap.capability_present,
            overridden: snap.overridden,
            state_since_epoch_s: snap.state_since_epoch_s,
            state_since_exact: snap.state_since_exact,
        })
        .collect()
}
