// Emergency off switch for owner-only answer refusals.
use crate::FeatureFlagSpec;
pub const HUMAN_ANSWER_GUARDS_FLAG: &str = "human_answer_guards";
pub const RANK: u32 = 471;
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: HUMAN_ANSWER_GUARDS_FLAG,
    description: "Require human answers for file-count exceptions, forwarded follow-up decisions and architectural-mismatch choices. DEFAULT ON. OFF disables these new refusals; existing authority checks and accurate author attribution remain.",
    category: "completion",
    default_enabled: true,
    capability_id: None,
};
