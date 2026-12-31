// Feature flag `mac_shared_merge_gates`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the Mac executor shared merge-gate kill switch.
pub const MAC_SHARED_MERGE_GATES_FLAG: &str = "mac_shared_merge_gates";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 495;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: MAC_SHARED_MERGE_GATES_FLAG,
    description: "Run the shared merge admission gates and board merge-facts load on Mac \
         Merge When Ready presses. DEFAULT ON. Kill switch: set false with \
         `bossctl flags set mac_shared_merge_gates false` to restore the previous Mac \
         admission path without loading optional merge preparation data.",
    category: "network",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::MAC_SHARED_MERGE_GATES_FLAG;
    use crate::tests::make_store;
    use tempfile::TempDir;

    #[test]
    fn mac_shared_merge_gates_defaults_on_and_can_be_disabled() {
        let tmp = TempDir::new().unwrap();
        let store = make_store(&tmp);
        store.load().unwrap();
        assert!(
            store.is_enabled(MAC_SHARED_MERGE_GATES_FLAG),
            "mac_shared_merge_gates must default enabled"
        );

        store.set(MAC_SHARED_MERGE_GATES_FLAG, false).unwrap();
        assert!(!store.is_enabled(MAC_SHARED_MERGE_GATES_FLAG));

        let reopened = make_store(&tmp);
        reopened.load().unwrap();
        assert!(!reopened.is_enabled(MAC_SHARED_MERGE_GATES_FLAG));
    }
}
