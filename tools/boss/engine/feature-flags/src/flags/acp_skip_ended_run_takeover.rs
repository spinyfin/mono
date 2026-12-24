// Kill switch for leaving ended runs alone in the periodic ACP takeover retry.

use crate::FeatureFlagSpec;

/// Feature flag name gating the ended-run check in the ACP takeover retry.
pub const ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG: &str = "acp_skip_ended_run_takeover";

pub const RANK: u32 = 1034;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG,
    description: "Do not reconnect to an ACP worker's session once its run has ended, even while its \
        process is still waiting to be reaped. Off restores the previous behaviour: the periodic \
        adoption pass reconnects to any live worker that has no session.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG;

    #[test]
    fn acp_skip_ended_run_takeover_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG));
        store.set(ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG, false).unwrap();
        assert!(!store.is_enabled(ACP_SKIP_ENDED_RUN_TAKEOVER_FLAG));
    }
}
