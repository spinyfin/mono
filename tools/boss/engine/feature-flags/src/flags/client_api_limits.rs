// Feature flag `client_api_limits`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the calibrated client gRPC transport and idle-reap kill switch.
pub const CLIENT_API_LIMITS_FLAG: &str = "client_api_limits";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 492;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_API_LIMITS_FLAG,
    description: "Enforce the empirically calibrated client gRPC message size, stream buffer \
         depth, HTTP/2 keepalive, and secondary coordinator idle-reap bounds. DEFAULT ON. \
         Kill switch: set false with `bossctl flags set client_api_limits false` to restore \
         tonic/hyper library transport defaults and disable automatic idle-instance reaping.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_API_LIMITS_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_api_limits_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_API_LIMITS_FLAG),
            "client_api_limits must default enabled"
        );

        store.set(CLIENT_API_LIMITS_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_API_LIMITS_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_API_LIMITS_FLAG));
    }
}
