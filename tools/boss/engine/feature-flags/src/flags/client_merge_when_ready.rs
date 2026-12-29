// Feature flag `client_merge_when_ready`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the phone BoardService Merge When Ready kill switch.
pub const CLIENT_MERGE_WHEN_READY_FLAG: &str = "client_merge_when_ready";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 494;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CLIENT_MERGE_WHEN_READY_FLAG,
    description: "Serve typed merge state and eligibility on NavigatorCard.merge \
         and the BoardService.MergeWhenReady RPC to phone clients, and advertise \
         handshake capability merge-when-ready/1. DEFAULT ON. Kill switch: set false \
         with `bossctl flags set client_merge_when_ready false` to omit the capability, \
         return UNIMPLEMENTED for MergeWhenReady, and omit NavigatorCard.merge without \
         affecting the Mac app.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CLIENT_MERGE_WHEN_READY_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn client_merge_when_ready_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG),
            "client_merge_when_ready must default enabled"
        );

        store.set(CLIENT_MERGE_WHEN_READY_FLAG, false).unwrap();
        assert!(!store.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(CLIENT_MERGE_WHEN_READY_FLAG));
    }
}
