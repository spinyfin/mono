// Kill switch for Bedrock HTTP 429 throttle telemetry ingestion.

use crate::FeatureFlagSpec;

/// Feature flag name gating Bedrock throttle telemetry ingestion.
pub const BEDROCK_THROTTLE_TELEMETRY_FLAG: &str = "bedrock_throttle_telemetry";

pub const RANK: u32 = 1031;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_THROTTLE_TELEMETRY_FLAG,
    description: "Tail each Bedrock worker's HTTP 429 retry telemetry, show the live retry attempt \
        and backoff on the worker, and raise a `driver_throttling_storm` condition on sustained \
        throttling. Observation only: it never changes concurrency or dispatch. Off stops reading \
        the telemetry and clears the retry text and storm condition immediately.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BEDROCK_THROTTLE_TELEMETRY_FLAG;

    #[test]
    fn bedrock_throttle_telemetry_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(BEDROCK_THROTTLE_TELEMETRY_FLAG));
        store.set(BEDROCK_THROTTLE_TELEMETRY_FLAG, false).unwrap();
        assert!(!store.is_enabled(BEDROCK_THROTTLE_TELEMETRY_FLAG));
    }
}
