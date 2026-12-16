use crate::FeatureFlagSpec;

pub const RANK: u32 = 1001;
pub const BEDROCK_USAGE_CAPTURE_FLAG: &str = "bedrock_usage_capture";
pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: BEDROCK_USAGE_CAPTURE_FLAG,
    description: "Capture Bedrock opencode usage sidecars. Off stops ingestion immediately while preserving recorded costs and durable sidecars for replay.",
    category: "dispatch",
    default_enabled: true,
    capability_id: None,
};
