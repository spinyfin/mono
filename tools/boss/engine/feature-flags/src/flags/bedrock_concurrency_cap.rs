// Kill switch for Bedrock's concurrency cap and its rate-limit requeue paths.

use crate::FeatureFlagSpec;

/// Feature flag name gating enforcement of Bedrock's concurrency cap.
pub const BEDROCK_CONCURRENCY_CAP_FLAG: &str = "bedrock_concurrency_cap";

pub const RANK: u32 = 1033;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_CONCURRENCY_CAP_FLAG,
    description: "Enforce Bedrock's concurrency cap (held pins, overflow of unpinned work) and \
        requeue Bedrock HTTP 429 failures with a three-retry budget and escalation. Off removes the cap entirely and \
        handles a Bedrock 429 as an ordinary worker error again. To keep a cap of one worker \
        without adaptive stepping, turn off `bedrock_adaptive_concurrency` instead.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BEDROCK_CONCURRENCY_CAP_FLAG;

    #[test]
    fn bedrock_concurrency_cap_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(BEDROCK_CONCURRENCY_CAP_FLAG));
        store.set(BEDROCK_CONCURRENCY_CAP_FLAG, false).unwrap();
        assert!(!store.is_enabled(BEDROCK_CONCURRENCY_CAP_FLAG));
    }
}
