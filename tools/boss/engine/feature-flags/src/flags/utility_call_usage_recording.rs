use crate::FeatureFlagSpec;

pub const UTILITY_CALL_USAGE_RECORDING_FLAG: &str = "utility_call_usage_recording";
pub const RANK: u32 = 1042;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: UTILITY_CALL_USAGE_RECORDING_FLAG,
    description: "Record the provider-reported token usage of each direct utility-model call (review guides, comment and merge-intent classification, finding decisions, live status, pane summaries, planner) so cost reports, experiment readouts and the Token Usage window include it. DEFAULT ON. Turn off to stop recording new calls; calls already recorded stay in reports, and `review_guide_single_call_v3` stops assigning arms while this is off.",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registered_on_and_operator_can_turn_it_off() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(UTILITY_CALL_USAGE_RECORDING_FLAG));
        store.set(UTILITY_CALL_USAGE_RECORDING_FLAG, false).unwrap();
        assert!(!store.is_enabled(UTILITY_CALL_USAGE_RECORDING_FLAG));
    }
}
