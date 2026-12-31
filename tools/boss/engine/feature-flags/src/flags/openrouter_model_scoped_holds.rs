use crate::FeatureFlagSpec;

pub const RANK: u32 = 2019;

pub const OPENROUTER_MODEL_SCOPED_HOLDS_FLAG: &str = "openrouter_model_scoped_holds";

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENROUTER_MODEL_SCOPED_HOLDS_FLAG,
    description: "Hold only the OpenRouter model that hit throttling or a host-policy refusal. Authentication, exhausted credits, and 403 refusals still hold every OpenRouter model. Off restores a driver-wide 30-minute hold for every OpenRouter plugin class.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::OPENROUTER_MODEL_SCOPED_HOLDS_FLAG;

    #[test]
    fn openrouter_model_scoped_holds_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(OPENROUTER_MODEL_SCOPED_HOLDS_FLAG));
        store.set(OPENROUTER_MODEL_SCOPED_HOLDS_FLAG, false).unwrap();
        assert!(!store.is_enabled(OPENROUTER_MODEL_SCOPED_HOLDS_FLAG));
    }
}
