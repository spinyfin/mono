// Kill switch for the merge-poller CI-not-moving fleet condition detector.

use crate::FeatureFlagSpec;

/// Feature flag name gating the CI-not-moving fleet condition detector.
pub const CI_STALL_DETECTION_FLAG: &str = "ci_stall_detection";

pub const RANK: u32 = 1008;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: CI_STALL_DETECTION_FLAG,
    description: "Detect when CI is not moving across open PRs (at least three PRs with \
        non-person-gated required checks pending and no check or job state change for the \
        configured stall threshold after automatic retries) and surface a live `ci_stalled` \
        operational condition via `GetConditions` / `bossctl conditions`. DEFAULT OFF. \
        Enable with `bossctl flags set ci_stall_detection on`; turning it off clears any \
        active CI stall condition immediately with no restart or DB edit.",
    category: "ci",
    default_enabled: false,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::CI_STALL_DETECTION_FLAG;

    #[test]
    fn ci_stall_detection_ships_off_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(!store.is_enabled(CI_STALL_DETECTION_FLAG));
        store.set(CI_STALL_DETECTION_FLAG, true).unwrap();
        assert!(store.is_enabled(CI_STALL_DETECTION_FLAG));
        store.set(CI_STALL_DETECTION_FLAG, false).unwrap();
        assert!(!store.is_enabled(CI_STALL_DETECTION_FLAG));
    }
}
