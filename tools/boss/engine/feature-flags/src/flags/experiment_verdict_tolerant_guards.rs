use crate::FeatureFlagSpec;

pub const RANK: u32 = 2015;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: "experiment_verdict_tolerant_guards",
    description: "Experiment verdicts tolerate up to 5% of an arm with missing token data, compare arms that record cache writes differently when that is like for like, say \"Cannot tell\" when a guard decides, and list finished experiments. Default on; turn off to restore the earlier rules, where any gap or class difference reads \"No clear difference\".",
    category: "reporting",
    default_enabled: true,
    capability_id: None,
};
