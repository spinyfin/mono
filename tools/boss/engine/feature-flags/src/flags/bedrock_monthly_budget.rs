// Kill switch for the Bedrock monthly dollar budget gate.

use crate::FeatureFlagSpec;

/// Feature flag name gating enforcement of the Bedrock monthly dollar budget.
pub const BEDROCK_MONTHLY_BUDGET_FLAG: &str = "bedrock_monthly_budget";

pub const RANK: u32 = 1046;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_MONTHLY_BUDGET_FLAG,
    description: "Hold new Bedrock launches when the estimated monthly list-price spend reaches the dollar limit \
        or cannot be established. Off releases budget-owned waits and reports no hold or near-limit state; spend is \
        still recorded and shown. Independent of `bedrock_concurrency_cap`.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};

#[cfg(test)]
mod tests {
    use super::BEDROCK_MONTHLY_BUDGET_FLAG;

    #[test]
    fn bedrock_monthly_budget_ships_on_and_toggles() {
        let dir = tempfile::TempDir::new().unwrap();
        let store = crate::tests::make_store(&dir);
        store.load().unwrap();
        assert!(store.is_enabled(BEDROCK_MONTHLY_BUDGET_FLAG));
        store.set(BEDROCK_MONTHLY_BUDGET_FLAG, false).unwrap();
        assert!(!store.is_enabled(BEDROCK_MONTHLY_BUDGET_FLAG));
    }
}
