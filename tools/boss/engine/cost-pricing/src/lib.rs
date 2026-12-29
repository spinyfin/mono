//! Version-specific API-equivalent estimates, never billing truth.
//! Unknown versions are unpriced. Run totals are never used as prompt sizes.

use boss_usage_report::{PricedTokens, PricingNotes, UsdEstimateResult, UsdEstimator};

mod table;
pub use table::MODEL_PRICING;
use table::model_pricing;

#[cfg(test)]
mod tests;

/// Kiro's published per-credit overage price in USD. Add-on credits are listed
/// at $0.04 per credit on every paid plan (Pro, Pro+, Pro Max, Power and teams).
/// Source: https://kiro.dev/pricing/ — retrieved 2026-12-29.
///
/// Model multipliers are already reflected in the credits Kiro charges, so
/// they are never applied again. This is a derived view of stored credits,
/// overridable in settings (`kiro.credit_usd_rate`); it is never billing truth.
macro_rules! kiro_credit_rate {
    ($rate:literal) => {
        pub const KIRO_USD_PER_CREDIT: f64 = $rate;
        /// Decimal-string form of the same rate for settings defaults.
        pub const KIRO_USD_PER_CREDIT_STR: &str = stringify!($rate);
    };
}
kiro_credit_rate!(0.04);

pub struct RateTableUsdEstimator;

impl UsdEstimator for RateTableUsdEstimator {
    fn estimate_usd(&self, model: &str, tokens: PricedTokens) -> Option<f64> {
        self.estimate_usd_detailed(model, tokens).map(|est| est.usd)
    }

    fn estimate_usd_detailed(&self, model: &str, tokens: PricedTokens) -> Option<UsdEstimateResult> {
        estimate_model_usd_detailed(model, tokens)
    }

    fn credit_usd_per_unit(&self, unit: &str) -> Option<f64> {
        (unit == boss_usage_report::PROVIDER_CREDIT_UNIT_KIRO).then_some(KIRO_USD_PER_CREDIT)
    }
}

/// Rate table estimator with a plan-specific Kiro per-credit rate override
/// (`kiro.credit_usd_rate`). Token pricing is identical to
/// [`RateTableUsdEstimator`]; only credit valuation changes.
#[derive(Debug, Clone, Copy)]
pub struct ConfiguredRateTableUsdEstimator {
    pub kiro_usd_per_credit: f64,
}

impl ConfiguredRateTableUsdEstimator {
    pub fn new(kiro_usd_per_credit: f64) -> Self {
        Self { kiro_usd_per_credit }
    }
}

impl UsdEstimator for ConfiguredRateTableUsdEstimator {
    fn estimate_usd(&self, model: &str, tokens: PricedTokens) -> Option<f64> {
        self.estimate_usd_detailed(model, tokens).map(|est| est.usd)
    }

    fn estimate_usd_detailed(&self, model: &str, tokens: PricedTokens) -> Option<UsdEstimateResult> {
        estimate_model_usd_detailed(model, tokens)
    }

    fn credit_usd_per_unit(&self, unit: &str) -> Option<f64> {
        (unit == boss_usage_report::PROVIDER_CREDIT_UNIT_KIRO).then_some(self.kiro_usd_per_credit)
    }
}

fn estimate_model_usd_detailed(model: &str, tokens: PricedTokens) -> Option<UsdEstimateResult> {
    let entry = model_pricing(model)?;
    let mut price = entry.base;
    let mut notes = PricingNotes::default();
    if let Some((threshold, long)) = entry.long {
        notes.context = Some(match tokens.prompt_tokens.filter(|&n| n >= 0) {
            Some(n) if n >= threshold => {
                price = long;
                "long-context tier from recorded peak/first prompt (run-wide approximation)"
            }
            Some(_) => "base tier from recorded peak/first prompt (run-wide approximation)",
            None => "base tier assumed: per-request prompt size not recorded",
        });
    }
    if entry.proxy {
        notes.proxy = Some("grok-4.6 list-price proxy for grok-4.6-build (no published Build price)");
    }
    if tokens.cache_creation_unreported {
        notes.unreported_cache_write = Some(if price.cache_write.is_some() {
            "cache writes were not reported; estimate may undercount billed cache writes"
        } else {
            "cache writes were not reported by the provider"
        });
    }
    // Recorded 5m/1h splits are Anthropic lifetimes, not OpenAI 30m/12h.
    // Until those lifetimes are captured, use the 30m fallback explicitly.
    let bedrock = matches!(entry.model, "global.amazon.ergo-1.0" | "us.amazon.ergo-1.0");
    let split = if entry.openai_cache || bedrock {
        (None, None)
    } else {
        (tokens.cache_creation_5m, tokens.cache_creation_1h)
    };
    let est = estimate_usd_detailed(
        price,
        tokens.input,
        tokens.output,
        tokens.cache_creation,
        split.0,
        split.1,
        tokens.cache_read,
    )?;
    Some(UsdEstimateResult {
        usd: est.usd,
        // Ergo has one known 30m write rate, not an unknown lifetime split.
        unsplit_cache_write: !bedrock && est.used_unsplit_cache_write_rate,
        notes,
    })
}

/// USD per million tokens. Short/long writes mean Claude 5m/1h or OpenAI
/// 30m/12h; Gemini and Grok do not publish a separate write token rate.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPriceUsdPerMillion {
    pub input: f64,
    pub output: f64,
    pub cache_write: Option<f64>,
    pub cache_write_long: Option<f64>,
    pub cache_read: Option<f64>,
}

/// Date the API list rates were last sourced; experiment estimates echo this version.
pub const PRICING_TABLE_AS_OF: &str = "2026-12-23";

pub fn price_for_model(model: &str) -> Option<ModelPriceUsdPerMillion> {
    model_pricing(model).map(|entry| entry.base)
}

/// Estimated USD for one run's recorded token counts under `price`, using a
/// single `cache_write` rate for `cache_creation_tokens`.
pub fn estimate_usd(
    price: ModelPriceUsdPerMillion,
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_read_tokens: i64,
) -> Option<f64> {
    estimate_usd_with_cache_split(
        price,
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        None,
        None,
        cache_read_tokens,
    )
}

/// Result of estimating one run's USD cost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UsdEstimate {
    pub usd: f64,
    /// `true` when non-zero cache-write tokens were priced at the single
    /// short-retention `cache_write` rate (Claude 5m / OpenAI 30m) — either
    /// because the run recorded no 5m/1h split, or because the model entry
    /// has `cache_write_long: None` and fell back to `cache_write` for non-zero
    /// 1-hour cache-write tokens.
    pub used_unsplit_cache_write_rate: bool,
}

/// Estimated USD for one run's recorded token counts under `price`.
/// When both `cache_creation_5m_tokens` and `cache_creation_1h_tokens` are
/// present, each lifetime is priced at its own rate (falling back to
/// `cache_write` for 1-hour tokens when `cache_write_long` is `None` but
/// `cache_write` is `Some`); otherwise `cache_creation_tokens` falls back to
/// the single `cache_write` rate.
pub fn estimate_usd_with_cache_split(
    price: ModelPriceUsdPerMillion,
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_creation_5m_tokens: Option<i64>,
    cache_creation_1h_tokens: Option<i64>,
    cache_read_tokens: i64,
) -> Option<f64> {
    estimate_usd_detailed(
        price,
        input_tokens,
        output_tokens,
        cache_creation_tokens,
        cache_creation_5m_tokens,
        cache_creation_1h_tokens,
        cache_read_tokens,
    )
    .map(|est| est.usd)
}

/// Detailed USD estimate for one run, also reporting whether non-zero
/// cache-write tokens fell back to the short-retention `cache_write` rate.
pub fn estimate_usd_detailed(
    price: ModelPriceUsdPerMillion,
    input_tokens: i64,
    output_tokens: i64,
    cache_creation_tokens: i64,
    cache_creation_5m_tokens: Option<i64>,
    cache_creation_1h_tokens: Option<i64>,
    cache_read_tokens: i64,
) -> Option<UsdEstimate> {
    const PER_MILLION: f64 = 1_000_000.0;
    let cache_cost = |tokens: i64, rate: Option<f64>| {
        if tokens == 0 {
            Some(0.0)
        } else {
            rate.map(|rate| tokens as f64 * rate)
        }
    };
    let (cache_write_cost, used_unsplit_cache_write_rate) = match (cache_creation_5m_tokens, cache_creation_1h_tokens) {
        (Some(tokens_5m), Some(tokens_1h)) => {
            let rate_1h = price.cache_write_long.or(price.cache_write);
            let used_fallback = tokens_1h > 0 && price.cache_write_long.is_none() && price.cache_write.is_some();
            let cost = cache_cost(tokens_5m, price.cache_write)? + cache_cost(tokens_1h, rate_1h)?;
            (cost, used_fallback)
        }
        _ => {
            let cost = cache_cost(cache_creation_tokens, price.cache_write)?;
            (cost, cache_creation_tokens > 0)
        }
    };
    let usd = (input_tokens as f64 * price.input
        + output_tokens as f64 * price.output
        + cache_write_cost
        + cache_cost(cache_read_tokens, price.cache_read)?)
        / PER_MILLION;
    Some(UsdEstimate {
        usd,
        used_unsplit_cache_write_rate,
    })
}
