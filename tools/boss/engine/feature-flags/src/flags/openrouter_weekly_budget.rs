use crate::FeatureFlagSpec;

pub const RANK: u32 = 1049;
pub const OPENROUTER_WEEKLY_BUDGET_FLAG: &str = "openrouter_weekly_budget";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: OPENROUTER_WEEKLY_BUDGET_FLAG,
    description: "Hold new OpenRouter launches when the weekly dollar limit is reached or spend cannot be established. Off releases budget-owned waits while keeping spend visible. Independent of Bedrock's monthly budget and OpenRouter's one-worker limit.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
#[cfg(test)]
mod tests {
    use super::OPENROUTER_WEEKLY_BUDGET_FLAG;

    #[test]
    fn openrouter_weekly_budget_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(OPENROUTER_WEEKLY_BUDGET_FLAG));
        store.set(OPENROUTER_WEEKLY_BUDGET_FLAG, false).unwrap();
        assert!(!store.is_enabled(OPENROUTER_WEEKLY_BUDGET_FLAG));
    }
}
