//! Refuse drivers whose progress hooks a remote host cannot install.
//!
//! A [`HookWiringDestination::DriverOwned`] driver installs its hooks together
//! with its worker permission policy, which a spoke neither receives nor
//! provisions. Such a spawn cannot succeed, so it is refused before a home is
//! provisioned.

use super::*;
use boss_engine_driver::{
    AgentDriver, HookWiringDestination, ProgressIngress, ProgressIngressKind, ProgressObservationConfig,
};
use boss_feature_flags::{FeatureFlagsStore, SPOKE_DRIVER_OWNED_HOOK_REFUSAL_FLAG};

/// Why this host refuses to spawn `driver_id`, or `None` when it does not.
pub(super) fn refusal(
    driver_id: &str,
    driver: &dyn AgentDriver,
    config: &ProgressObservationConfig,
    flags_environment: &BTreeMap<String, String>,
) -> Option<String> {
    // Classify by kind first: a file-tail driver resolves the run's home to
    // describe its wiring, and that home does not exist before provisioning.
    if driver.progress_ingress_kind() != ProgressIngressKind::HookCallback {
        return None;
    }
    let ProgressIngress::HookCallback(wiring) = driver.progress_observation_wiring(config) else {
        return None;
    };
    if wiring.destination == HookWiringDestination::WorkerSettingsFile || !enabled(flags_environment) {
        return None;
    }
    Some(format!(
        "driver `{driver_id}` installs its own progress hooks, which a remote host cannot do; \
         run it on the local host"
    ))
}

/// The hub's kill switch, read from this host's replica. Defaults to on.
fn enabled(flags_environment: &BTreeMap<String, String>) -> bool {
    flags_environment
        .get(boss_engine_driver::github_repo_admin_guard::FEATURE_FLAGS_PATH_ENV)
        .is_none_or(|path| FeatureFlagsStore::new(path.into()).peek_enabled(SPOKE_DRIVER_OWNED_HOOK_REFUSAL_FLAG))
}
