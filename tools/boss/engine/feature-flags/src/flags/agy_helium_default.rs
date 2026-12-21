use crate::FeatureFlagSpec;

pub const AGY_HELIUM_DEFAULT_FLAG: &str = "agy_helium_default";
pub const RANK: u32 = 1001;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: AGY_HELIUM_DEFAULT_FLAG,
    description: "Route Antigravity (agy) light, standard, and review tiers to Gemini Helium (gemini-helium-{low,medium,high,xhigh}) while keeping Gemini 4 Carbon for design and investigation. Turn off to restore the previous Gemini 4 Hydrogen (light) and Gemini 4 Neon (standard/review) split immediately at runtime with no restart.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
