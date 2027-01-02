// Feature flag `client_operator_api`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the operator `boss.client.v1` gRPC API kill switch.
pub const CLIENT_OPERATOR_API_FLAG: &str = "client_operator_api";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 494;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_OPERATOR_API_FLAG,
    description: "Serve operator-only boss.client.v1 RPCs to local bossctl callers. \
         DEFAULT ON. Gates dispatch controls (pause, resume, state, conditions, focus, \
         concurrency, stuck report, selected product, device-listener setting), \
         CI job log/retry, the worker-inspection RPCs on RunsService, flags, \
         driver traffic, review start, review drivers, and merge-clicks. Turning \
         it off makes those commands use the older frontend socket. \
         Set false with `bossctl flags set client_operator_api off`.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_OPERATOR_API_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_operator_api_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_OPERATOR_API_FLAG),
            "client_operator_api must default enabled"
        );

        store.set(CLIENT_OPERATOR_API_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_OPERATOR_API_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_OPERATOR_API_FLAG));
    }
}
