//! What a run sent through a model gateway that routes to several serving
//! providers (OpenRouter): request counts, token sums and reported cost.
//!
//! One record covers every HTTP response a run got from one serving provider,
//! so a run routed to two providers holds two records. The figures are the
//! provider's own: `prompt_tokens` includes cached and cache-write tokens, and
//! `completion_tokens` includes reasoning tokens. They are kept beside the run's
//! token columns and never added into them.

/// `run_provider_requests.gateway` for OpenRouter.
pub const OPENROUTER_GATEWAY: &str = "openrouter";

/// One serving provider's share of a run's gateway traffic.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ProviderRequestRecord {
    /// The gateway the requests went through.
    #[builder(default = OPENROUTER_GATEWAY.to_owned())]
    pub gateway: String,
    /// The provider that answered, as the gateway named it. Empty when the
    /// response named none, as with a rejected or rate-limited request.
    #[builder(default)]
    pub serving_provider: String,
    /// HTTP responses received, retries included.
    #[builder(default)]
    pub requests: i64,
    /// Responses refused for rate limiting, including one delivered in-stream.
    #[builder(default)]
    pub throttled: i64,
    /// Responses that did not complete a generation, throttled ones included.
    #[builder(default)]
    pub failed: i64,
    /// Successful responses that carried no reported cost.
    #[builder(default)]
    pub uncosted: i64,
    #[builder(default)]
    pub prompt_tokens: i64,
    #[builder(default)]
    pub cached_tokens: i64,
    #[builder(default)]
    pub cache_write_tokens: i64,
    #[builder(default)]
    pub completion_tokens: i64,
    /// The cost the gateway reported, in billionths of a US dollar. It excludes
    /// OpenRouter's 5.5% card fee, which is charged when credit is bought.
    #[builder(default)]
    pub reported_cost_nanos: i64,
}
