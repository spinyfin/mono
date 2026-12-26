//! Amazon Bedrock model vocabulary for the OpenCode ACP harness.

pub const MODEL: &str = "global.amazon.ergo-1.0";
pub const MODEL_OPTION: &str = "amazon-bedrock/global.amazon.ergo-1.0";

/// Whether `model` is the one Bedrock model the pinned OpenCode runtime is
/// configured with, under either its bare or provider-qualified name.
pub fn accepts_model(model: &str) -> bool {
    model == MODEL || model == MODEL_OPTION
}
