//! Pinned OpenRouter trial models and their approved zero-data-retention endpoints.
//!
//! Endpoint metadata retrieved without credentials from OpenRouter's public API
//! on 2026-12-31:
//! - `https://openrouter.ai/api/v1/models/amazon/ergo-1.0/endpoints`
//! - `https://openrouter.ai/api/v1/endpoints/zdr`
//! - `https://openrouter.ai/api/v1/models/deepseek/deepseek-v4.1-flash-1214/endpoints`
//!
//! Per OpenRouter's provider-selection docs
//! (`https://openrouter.ai/docs/guides/routing/provider-selection.md`), the
//! `quantizations` filter recognizes `"unknown"` for hosts that state no weight
//! precision; omitting `"unknown"` would exclude Reka and Amazon Bedrock for
//! `amazon/ergo-1.0`.
//!
//! Adding a model is one row in the `driver-model-compat` table plus its
//! definition here; [`definition`] does not compile without it.
//!
//! Routing is per model. DeepSeek sends no `provider.order`, which keeps
//! OpenRouter's sticky routing and its prompt-cache reuse. A model with
//! `ordered_hosts` sends `provider.order` instead: that disables OpenRouter's
//! stickiness, so the plugin keeps the last successful host first itself.
//!
//! Prices below are in micro-USD per million tokens (`$1.00/M = 1_000_000`),
//! matching OpenRouter's per-host listing before its 5.5% card-credit fee.

use serde_json::{Value, json};

use super::profile::OpencodeModelSpec;

pub use boss_driver_model_compat::openrouter::{
    ALL_MODELS, DEEPSEEK_FLASH_MODEL, DEEPSEEK_FLASH_MODEL_OPTION, ERGO_MODEL, ERGO_MODEL_OPTION, MODEL, MODEL_OPTION,
    OpenRouterModelId, accepts_model, normalize_model,
};
pub const API_BASE_URL: &str = "https://openrouter.ai/api/v1";
pub const ENDPOINT_ENV: &str = "BOSS_OPENROUTER_ENDPOINT";

/// Per-million-token rates in micro-USD (`$1.00 / 1M tokens = 1_000_000`).
/// Used only when OpenRouter omits `usage.cost` on a response or when
/// estimating from `work_runs` token totals without per-request rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenRatesMicroUsd {
    pub input: i128,
    pub cache_read: i128,
    pub output: i128,
}

/// One approved ZDR endpoint for an OpenRouter model.
pub struct OpenRouterEndpoint {
    /// Exact endpoint tag sent in `provider.only`.
    pub tag: &'static str,
    /// Exact `provider` name OpenRouter reports in responses.
    pub provider_name: &'static str,
    /// Stated weight precision from the public listing, or `None` when the host
    /// reports `"unknown"` (not stated).
    pub precision: Option<&'static str>,
    /// Per-host rates from the public listing, when used for per-host fallback
    /// estimation. `None` defers to the model's `fallback_estimate_rates`.
    pub rates: Option<TokenRatesMicroUsd>,
}

pub struct OpenRouterModel {
    pub spec: OpencodeModelSpec,
    /// When set, `endpoints` is a preference order: the plugin sends it as
    /// `provider.order`, led by the run's last successful host. When unset,
    /// OpenRouter chooses the host.
    pub ordered_hosts: bool,
    pub endpoints: &'static [OpenRouterEndpoint],
    /// Quantization filter sent in `provider.quantizations`. Must include
    /// `"unknown"` when any approved host states no precision.
    pub quantizations: &'static [&'static str],
    /// Fallback micro-USD/M rates when a response omits `usage.cost` and no
    /// per-host rate matches (or when estimating from `work_runs` totals).
    pub fallback_estimate_rates: TokenRatesMicroUsd,
}

impl OpenRouterModel {
    pub fn endpoint_tags(&self) -> Vec<&'static str> {
        self.endpoints.iter().map(|endpoint| endpoint.tag).collect()
    }

    pub fn approved_provider_names(&self) -> Vec<&'static str> {
        let mut names = Vec::with_capacity(self.endpoints.len());
        for endpoint in self.endpoints {
            if !names.contains(&endpoint.provider_name) {
                names.push(endpoint.provider_name);
            }
        }
        names
    }

    /// Rates used to estimate an uncosted response or token total for this
    /// model, preferring the serving host's listed rates when known.
    pub fn estimate_rates(&self, serving_provider: Option<&str>) -> TokenRatesMicroUsd {
        serving_provider
            .and_then(|name| self.host_rates(name))
            .unwrap_or(self.fallback_estimate_rates)
    }

    /// The serving host's own listed rates, when this model records them.
    pub fn host_rates(&self, serving_provider: &str) -> Option<TokenRatesMicroUsd> {
        self.endpoints
            .iter()
            .find(|endpoint| endpoint.provider_name == serving_provider)
            .and_then(|endpoint| endpoint.rates)
    }
}

pub const DEEPSEEK_FLASH: OpenRouterModel = OpenRouterModel {
    spec: OpencodeModelSpec {
        id: DEEPSEEK_FLASH_MODEL,
        option: DEEPSEEK_FLASH_MODEL_OPTION,
        display_name: "DeepSeek V4.1 Flash (December 14, 2026)",
        reasoning: true,
        context_limit: 1_048_576,
        output_limit: 128_000,
    },
    ordered_hosts: false,
    // Approved fp8 ZDR hosts. DeepSeek hosts carry no per-host rates; uncosted
    // usage is estimated at fallback_estimate_rates ($0.10 / $0.0025 / $0.375
    // per million tokens).
    endpoints: &[
        OpenRouterEndpoint {
            tag: "morph/fp8",
            provider_name: "Morph",
            precision: Some("fp8"),
            rates: None,
        },
        OpenRouterEndpoint {
            tag: "doubleword/fp8",
            provider_name: "Doubleword",
            precision: Some("fp8"),
            rates: None,
        },
        OpenRouterEndpoint {
            tag: "parasail/fp8",
            provider_name: "Parasail",
            precision: Some("fp8"),
            rates: None,
        },
        OpenRouterEndpoint {
            tag: "deepinfra/fp8",
            provider_name: "DeepInfra",
            precision: Some("fp8"),
            rates: None,
        },
        OpenRouterEndpoint {
            tag: "cohere/fp8",
            provider_name: "Cohere",
            precision: Some("fp8"),
            rates: None,
        },
    ],
    quantizations: &["fp8"],
    fallback_estimate_rates: TokenRatesMicroUsd {
        input: 100_000,
        cache_read: 2_500,
        output: 375_000,
    },
};

/// Amazon Ergo 1.0 approved ZDR hosts (snapshot retrieved 2026-12-31).
///
/// Excluded hosts:
/// - `akashml/fp4` (AkashML): not on OpenRouter's ZDR list.
/// - `chutes/mxfp4` (Chutes): not on OpenRouter's ZDR list.
/// - `amazon-bedrock/us`: same operator as `amazon-bedrock/global` at +10% cost.
/// - `doubleword/mxfp4/eu`, `inference-net/mxfp4/us`: regional duplicates of
///   already-listed independent operators.
///
/// Ranking: unstated-precision hosts before 4-bit hosts (the listing does not
/// show they run a reduced-precision checkpoint). Within unstated precision,
/// `parallel_tool_calls` first. Within 4-bit, mxfp4 before fp4, then listed
/// output price ascending. A run starts on the first host, stays on the last
/// host that answered, and moves down the list when a host is throttled or
/// fails:
/// 1. `reka` — unstated precision; 100% 5m/30m/1d uptime; tools + parallel_tool_calls.
/// 2. `amazon-bedrock/global` — unstated precision; 100% 5m/30m/1d uptime; tools (no parallel_tool_calls).
/// 3. `inference-net/mxfp4` — 4-bit (mxfp4); 100% 5m/30m/1d uptime; lowest output price ($2.10/M).
/// 4. `doubleword/mxfp4` — 4-bit (mxfp4); 99.87% 1d / 100% 30m uptime; lowest cache-read price ($0.0297/M).
/// 5. `wafer/mxfp4` — 4-bit (mxfp4); 100% 5m/30m/1d uptime; tools + parallel_tool_calls.
/// 6. `morph/fp4` — 4-bit (fp4); 97.98% 1d / 100% 5m/30m uptime; lowest input price ($0.879/M).
///
/// All six report `status: 0`, `max_completion_tokens: 131072`,
/// `supports_implicit_caching: true`, and `tools`/`tool_choice`/`reasoning`/
/// `structured_outputs`. No tool-call reliability figures are published in the
/// endpoints API; reliability is unknown until the first pinned run.
pub const ERGO: OpenRouterModel = OpenRouterModel {
    spec: OpencodeModelSpec {
        id: ERGO_MODEL,
        option: ERGO_MODEL_OPTION,
        display_name: "Amazon Ergo 1.0 (OpenRouter)",
        reasoning: true,
        // Bounded to the smallest context length across approved endpoints
        // (`amazon-bedrock/global`: 1,048,568; others: 1,048,576).
        context_limit: 1_048_568,
        output_limit: 128_000,
    },
    ordered_hosts: true,
    endpoints: &[
        OpenRouterEndpoint {
            tag: "reka",
            provider_name: "Reka",
            precision: None,
            rates: Some(TokenRatesMicroUsd {
                input: 1_000_000,
                cache_read: 30_000,
                output: 3_000_000,
            }),
        },
        OpenRouterEndpoint {
            tag: "amazon-bedrock/global",
            provider_name: "Amazon Bedrock",
            precision: None,
            rates: Some(TokenRatesMicroUsd {
                input: 1_000_000,
                cache_read: 30_000,
                output: 3_000_000,
            }),
        },
        OpenRouterEndpoint {
            tag: "inference-net/mxfp4",
            provider_name: "InferenceNet",
            precision: Some("mxfp4"),
            rates: Some(TokenRatesMicroUsd {
                input: 900_000,
                cache_read: 30_000,
                output: 2_100_000,
            }),
        },
        OpenRouterEndpoint {
            tag: "doubleword/mxfp4",
            provider_name: "Doubleword",
            precision: Some("mxfp4"),
            rates: Some(TokenRatesMicroUsd {
                input: 900_000,
                cache_read: 29_700,
                output: 2_700_000,
            }),
        },
        OpenRouterEndpoint {
            tag: "wafer/mxfp4",
            provider_name: "Wafer",
            precision: Some("mxfp4"),
            rates: Some(TokenRatesMicroUsd {
                input: 1_000_000,
                cache_read: 30_000,
                output: 3_000_000,
            }),
        },
        OpenRouterEndpoint {
            tag: "morph/fp4",
            provider_name: "Morph",
            precision: Some("fp4"),
            rates: Some(TokenRatesMicroUsd {
                input: 879_000,
                cache_read: 30_000,
                output: 2_634_000,
            }),
        },
    ],
    // OpenRouter documents "unknown" as a quantization filter value; omitting it
    // would silently exclude Reka and Amazon Bedrock.
    quantizations: &["fp4", "mxfp4", "unknown"],
    // Dearest across the six approved endpoints ($1.00 / $0.03 / $3.00 per M).
    fallback_estimate_rates: TokenRatesMicroUsd {
        input: 1_000_000,
        cache_read: 30_000,
        output: 3_000_000,
    },
};

/// The definition of a table row.
pub fn definition(model: OpenRouterModelId) -> &'static OpenRouterModel {
    match model {
        OpenRouterModelId::DeepSeekFlash => &DEEPSEEK_FLASH,
        OpenRouterModelId::Ergo => &ERGO,
    }
}

/// Look up an OpenRouter model definition by canonical id or opencode option.
pub fn find(model: &str) -> Option<&'static OpenRouterModel> {
    OpenRouterModelId::parse(model).map(definition)
}

/// Build the `openrouter-policy.json` written into a run's opencode home.
///
/// `check_response_host` makes the plugin refuse a response that no approved
/// host can be verified to have served. The request-side routing restrictions
/// are sent either way.
pub fn policy_for(model: &OpenRouterModel, endpoint_override: Option<&str>, check_response_host: bool) -> Value {
    let mut provider = serde_json::Map::new();
    provider.insert("zdr".to_owned(), json!(true));
    provider.insert("data_collection".to_owned(), json!("deny"));
    provider.insert("only".to_owned(), json!(model.endpoint_tags()));
    if !model.quantizations.is_empty() {
        provider.insert("quantizations".to_owned(), json!(model.quantizations));
    }
    provider.insert("allow_fallbacks".to_owned(), json!(true));
    let mut policy = json!({
        "model": model.spec.id,
        "base_url": super::config::loopback_bedrock_endpoint(endpoint_override)
            .unwrap_or_else(|| API_BASE_URL.to_owned()),
        // Checked on responses by the plugin; never forwarded in request bodies.
        "approved_providers": model.approved_provider_names(),
        "check_response_host": check_response_host,
        "provider": Value::Object(provider),
    });
    if model.ordered_hosts {
        // The plugin turns this into each request's `provider.order`.
        policy["host_preference"] = model
            .endpoints
            .iter()
            .map(|endpoint| json!({"tag": endpoint.tag, "provider_name": endpoint.provider_name}))
            .collect();
    }
    policy
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_table_row_resolves_to_its_own_definition() {
        for &model in OpenRouterModelId::ALL {
            for name in [model.id(), model.option()] {
                let found = find(name).expect(name);
                assert_eq!(found.spec.id, model.id(), "{name}");
                assert_eq!(found.spec.option, model.option(), "{name}");
            }
        }
    }
}
