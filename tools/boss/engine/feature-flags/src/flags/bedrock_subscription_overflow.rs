// Kill switch for Bedrock overflow-only routing.

use crate::FeatureFlagSpec;

/// Feature flag name gating the Bedrock overflow-only routing mode.
pub const BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG: &str = "bedrock_subscription_overflow";

pub const RANK: u32 = 1048;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG,
    description: "Allow the Bedrock overflow-only routing mode (`bossctl dispatch bedrock-routing --set overflow-only`): \
        Bedrock leaves the traffic split and takes routine work only when every subscription driver that could take \
        it is exhausted. Off ignores the stored mode, so Bedrock takes its share of the split again. The mode itself \
        defaults to share-of-split.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG;

    #[test]
    fn bedrock_subscription_overflow_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG));
        store.set(BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG, false).unwrap();
        assert!(!store.is_enabled(BEDROCK_SUBSCRIPTION_OVERFLOW_FLAG));
    }
}
