// Kill switch for adaptive Amazon Bedrock worker concurrency transitions.

use crate::FeatureFlagSpec;

/// Feature flag name gating adaptive Amazon Bedrock concurrency step-up and
/// step-down transitions. When disabled, Bedrock falls back to a static
/// 1-worker concurrency cap (never unlimited).
pub const BEDROCK_ADAPTIVE_CONCURRENCY_FLAG: &str = "bedrock_adaptive_concurrency";

pub const RANK: u32 = 1032;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_ADAPTIVE_CONCURRENCY_FLAG,
    description: "Enable adaptive Amazon Bedrock concurrency transitions (activity-gated \
        step-up toward the Bedrock maximum workers setting and storm / terminal-429 \
        step-down). Off pins Bedrock to a static 1-worker concurrency cap, whatever that \
        maximum is, and never uncaps it.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BEDROCK_ADAPTIVE_CONCURRENCY_FLAG;

    #[test]
    fn bedrock_adaptive_concurrency_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(BEDROCK_ADAPTIVE_CONCURRENCY_FLAG));
        store.set(BEDROCK_ADAPTIVE_CONCURRENCY_FLAG, false).unwrap();
        assert!(!store.is_enabled(BEDROCK_ADAPTIVE_CONCURRENCY_FLAG));
    }
}
