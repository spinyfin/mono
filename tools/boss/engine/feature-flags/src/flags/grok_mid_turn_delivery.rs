use crate::FeatureFlagSpec;

pub const RANK: u32 = 1000;
pub const GROK_MID_TURN_DELIVERY_FLAG: &str = "grok_mid_turn_delivery";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: GROK_MID_TURN_DELIVERY_FLAG,
    description: "Reach a working Grok worker mid-turn: brief edits and typed input are taken at its next tool boundary, and an interrupting probe cancels the turn with Ctrl+C. Off refuses mid-turn input until the turn ends and interrupts with Escape, which Grok 1.0.112 ignores.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
