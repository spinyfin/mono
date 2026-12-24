// Kill switch for request-confirmed Bedrock step-up credit.
use crate::FeatureFlagSpec;

pub const BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG: &str = "bedrock_request_confirmed_crediting";
pub const RANK: u32 = 1037;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG,
    description: "Require responses to confirm Bedrock active time and discard time-only probe windows. Off restores independent accumulation of active time and requests.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG;

    #[test]
    fn request_confirmed_crediting_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG));
        store.set(BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG, false).unwrap();
        assert!(!store.is_enabled(BEDROCK_REQUEST_CONFIRMED_CREDITING_FLAG));
    }
}
