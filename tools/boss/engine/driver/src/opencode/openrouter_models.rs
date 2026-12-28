//! Pinned OpenRouter trial model and its approved fp8 endpoints.

use serde_json::{Value, json};

use super::profile::OpencodeModelSpec;

pub use boss_driver_model_compat::openrouter::{MODEL, MODEL_OPTION, accepts_model};
pub const API_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const ENDPOINT_ENV: &str = "BOSS_OPENROUTER_ENDPOINT";

pub struct OpenRouterModel {
    pub spec: OpencodeModelSpec,
    pub endpoints: &'static [&'static str],
}

pub const DEEPSEEK_FLASH: OpenRouterModel = OpenRouterModel {
    spec: OpencodeModelSpec {
        id: MODEL,
        option: MODEL_OPTION,
        display_name: "DeepSeek V4.1 Flash (December 14, 2026)",
        reasoning: true,
        context_limit: 1_048_576,
        output_limit: 128_000,
    },
    endpoints: &[
        "morph/fp8",
        "doubleword/fp8",
        "parasail/fp8",
        "deepinfra/fp8",
        "cohere/fp8",
    ],
};

pub fn policy(endpoint_override: Option<&str>) -> Value {
    json!({
        "model": DEEPSEEK_FLASH.spec.id,
        "base_url": super::config::loopback_bedrock_endpoint(endpoint_override)
            .unwrap_or_else(|| API_BASE_URL.to_owned()),
        // An explicit order disables OpenRouter's prompt-cache stickiness.
        "provider": {"zdr": true, "data_collection": "deny", "only": DEEPSEEK_FLASH.endpoints,
            "quantizations": ["fp8"], "allow_fallbacks": true},
    })
}
