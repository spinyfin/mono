//! Static provider profiles for the opencode ACP driver.
//!
//! Bedrock and OpenRouter share provisioning, transport and guards while
//! retaining separate credentials, policy, telemetry and error handling.

use std::path::Path;

use crate::{DriverDescriptor, ModelMenu, ProviderLimitSignal, WorkerErrorClass};

use super::config;

/// Model metadata rendered into `opencode.json` and exposed through the driver
/// model menu.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct OpencodeModelSpec {
    pub id: &'static str,
    pub option: &'static str,
    pub display_name: &'static str,
    pub reasoning: bool,
    pub context_limit: u64,
    pub output_limit: u64,
}

/// Static configuration describing one opencode-hosted provider.
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub struct OpencodeProviderProfile {
    pub slug: &'static str,
    pub label: &'static str,
    pub display_name: &'static str,
    pub transcript_namespace: &'static str,
    pub opencode_provider_id: &'static str,
    pub sdk_package: Option<&'static str>,
    pub model: OpencodeModelSpec,
    pub plugin_filename: &'static str,
    pub plugin_bytes: &'static [u8],
    pub shared_plugin_filename: &'static str,
    pub shared_plugin_bytes: &'static [u8],
    pub credential_filename: &'static str,
    pub credential_env_var: &'static str,
    /// Env var whose value is a loopback ConverseStream override. Production
    /// leaves this unset. Read by [`Self::default_endpoint_override`].
    pub endpoint_env_var: &'static str,
    pub default_api_base_url: Option<&'static str>,
    pub aws_region: Option<&'static str>,
    pub env_unset_prefixes: &'static [&'static str],
    /// Sidecar filename recorded beside `usage.jsonl` when this profile feeds
    /// the Bedrock throttle monitor. `None` excludes runs from monitoring.
    pub throttle_sidecar_file: Option<&'static str>,
    pub error_classifier: fn(&str) -> WorkerErrorClass,
    pub provider_limit_extractor: fn(&str, i64) -> Option<ProviderLimitSignal>,
    pub read_credential: fn() -> Option<String>,
    pub read_credential_from: fn(&Path) -> Option<String>,
    pub descriptor: &'static DriverDescriptor,
}

impl OpencodeProviderProfile {
    /// Isolated-engine / mock ConverseStream override. Test-support Bedrock
    /// inputs take precedence when present; otherwise this reads
    /// [`Self::endpoint_env_var`].
    pub fn default_endpoint_override(&self) -> Option<String> {
        match self.slug {
            boss_protocol::DRIVER_SLUG_BEDROCK => {
                if let Some(inputs) = crate::test_support::bedrock::inputs() {
                    return inputs.endpoint;
                }
            }
            boss_protocol::DRIVER_SLUG_OPENROUTER => {
                if let Some(inputs) = crate::test_support::openrouter::inputs() {
                    return inputs.endpoint;
                }
            }
            _ => {}
        }
        std::env::var(self.endpoint_env_var).ok()
    }
}

static BEDROCK_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: boss_protocol::DRIVER_SLUG_BEDROCK,
    harness: boss_protocol::harness_for_driver("bedrock"),
    label: boss_protocol::DRIVER_LABEL_BEDROCK,
    binary: "opencode",
    config_dir: ".opencode",
    agent_rules_filename: "AGENTS.md",
    initial_prompt_filename: "initial-prompt.txt",
    model_menu: ModelMenu {
        work_type_policy: None,
        resolve_model_effort: None,
        engine_default: config::MODEL,
        effort_value_for_level: |_| None,
        default_model_for_level: |_| config::MODEL,
        model_for_reasoning: |_| config::MODEL,
        review_model_for_tier: |_| config::MODEL,
        design_investigation_model: None,
        investigation_routing: None,
        prompt_addendum_for_level: |level| match level {
            boss_protocol::EffortLevel::Large | boss_protocol::EffortLevel::Max => {
                Some(crate::LARGE_EFFORT_PROMPT_ADDENDUM)
            }
            _ => None,
        },
        model_requires_auto_permissions: |_| false,
        model_belongs_to_driver: boss_driver_model_compat::opencode::accepts_model,
    },
};

pub static BEDROCK_PROFILE: OpencodeProviderProfile = OpencodeProviderProfile {
    slug: boss_protocol::DRIVER_SLUG_BEDROCK,
    label: boss_protocol::DRIVER_LABEL_BEDROCK,
    display_name: "opencode Bedrock",
    transcript_namespace: "bedrock",
    opencode_provider_id: "amazon-bedrock",
    sdk_package: None,
    model: OpencodeModelSpec {
        id: config::MODEL,
        option: config::MODEL_OPTION,
        display_name: "Amazon Ergo 1.0 (Global)",
        // Ergo returns encrypted reasoningContent.redactedContent on ConverseStream
        // with no setting for readable reasoning or effort. The default-off
        // bedrock_opencode_skip_low_reasoning_effort flag, when turned on, renders
        // this as false, dropping opencode's behavior of synthesizing Nova
        // effort variants and injecting
        // additionalModelRequestFields.reasoningConfig.maxReasoningEffort="low".
        reasoning: true,
        context_limit: 1_048_568,
        output_limit: 128_000,
    },
    plugin_filename: "boss-bedrock-plugin.mjs",
    plugin_bytes: include_bytes!("../../../../opencode-acp/boss-bedrock-plugin.mjs"),
    shared_plugin_filename: "boss-opencode-shared.mjs",
    shared_plugin_bytes: include_bytes!("../../../../opencode-acp/boss-opencode-shared.mjs"),
    credential_filename: "bedrock-token",
    credential_env_var: crate::bedrock_credentials::AWS_BEARER_TOKEN_BEDROCK_ENV,
    endpoint_env_var: config::BOSS_BEDROCK_ENDPOINT_ENV,
    default_api_base_url: Some("https://bedrock-runtime.us-east-2.amazonaws.com"),
    aws_region: Some(crate::bedrock_credentials::BEDROCK_AWS_REGION),
    env_unset_prefixes: &["AWS_", "OPENCODE_"],
    throttle_sidecar_file: Some(crate::THROTTLE_EVENTS_FILE),
    error_classifier: super::classify_provider_error,
    provider_limit_extractor: super::extract_bedrock_provider_limit,
    read_credential: crate::read_bedrock_bearer_token,
    read_credential_from: crate::read_bedrock_bearer_token_from,
    descriptor: &BEDROCK_DESCRIPTOR,
};

static OPENROUTER_DESCRIPTOR: DriverDescriptor = DriverDescriptor {
    name: boss_protocol::DRIVER_SLUG_OPENROUTER,
    harness: boss_protocol::harness_for_driver("openrouter"),
    label: boss_protocol::DRIVER_LABEL_OPENROUTER,
    binary: "opencode",
    config_dir: ".opencode",
    agent_rules_filename: "AGENTS.md",
    initial_prompt_filename: "initial-prompt.txt",
    model_menu: ModelMenu {
        work_type_policy: None,
        resolve_model_effort: None,
        engine_default: super::openrouter_models::MODEL,
        effort_value_for_level: |_| None,
        default_model_for_level: |_| super::openrouter_models::MODEL,
        model_for_reasoning: |_| super::openrouter_models::MODEL,
        review_model_for_tier: |_| super::openrouter_models::MODEL,
        design_investigation_model: None,
        investigation_routing: None,
        prompt_addendum_for_level: |level| match level {
            boss_protocol::EffortLevel::Large | boss_protocol::EffortLevel::Max => {
                Some(crate::LARGE_EFFORT_PROMPT_ADDENDUM)
            }
            _ => None,
        },
        model_requires_auto_permissions: |_| false,
        model_belongs_to_driver: super::openrouter_models::accepts_model,
    },
};

pub static OPENROUTER_PROFILE: OpencodeProviderProfile = OpencodeProviderProfile {
    slug: boss_protocol::DRIVER_SLUG_OPENROUTER,
    label: boss_protocol::DRIVER_LABEL_OPENROUTER,
    display_name: "opencode OpenRouter",
    transcript_namespace: "openrouter",
    opencode_provider_id: "openrouter",
    sdk_package: Some("@openrouter/ai-sdk-provider"),
    model: super::openrouter_models::DEEPSEEK_FLASH.spec,
    plugin_filename: "boss-openrouter-plugin.mjs",
    plugin_bytes: include_bytes!("../../../../opencode-acp/boss-openrouter-plugin.mjs"),
    shared_plugin_filename: "boss-opencode-shared.mjs",
    shared_plugin_bytes: include_bytes!("../../../../opencode-acp/boss-opencode-shared.mjs"),
    credential_filename: "openrouter-key",
    credential_env_var: crate::openrouter_credentials::BOSS_OPENROUTER_API_KEY_ENV,
    endpoint_env_var: super::openrouter_models::ENDPOINT_ENV,
    default_api_base_url: Some(super::openrouter_models::API_BASE_URL),
    aws_region: None,
    env_unset_prefixes: &["AWS_", "OPENCODE_", "OPENROUTER_", "BOSS_OPENROUTER_"],
    throttle_sidecar_file: None,
    error_classifier: super::openrouter::classify_error,
    provider_limit_extractor: super::openrouter::extract_provider_limit,
    read_credential: crate::openrouter_credentials::read_key,
    read_credential_from: crate::openrouter_credentials::read_key_from,
    descriptor: &OPENROUTER_DESCRIPTOR,
};
