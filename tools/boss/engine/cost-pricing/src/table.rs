//! Standard API list rates in USD per million tokens. Subscription invoices,
//! speed premiums, tools, and storage charges are not represented here.

use super::ModelPriceUsdPerMillion as Price;

#[derive(Clone, Copy)]
pub struct ModelPricing {
    pub model: &'static str,
    pub base: Price,
    /// Inclusive lower bound for the higher tier.
    pub long: Option<(i64, Price)>,
    pub openai_cache: bool,
    pub proxy: bool,
}

const fn price(input: f64, output: f64, write: Option<f64>, long_write: Option<f64>, read: f64) -> Price {
    Price {
        input,
        output,
        cache_write: write,
        cache_write_long: long_write,
        cache_read: Some(read),
    }
}

pub const MODEL_PRICING: &[ModelPricing] = &[
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-23.
    // Global list rates with 5m and 1h cache writes; no long-context tier.
    ModelPricing {
        model: "claude-haiku-4-5",
        base: price(1., 5., Some(1.25), Some(2.), 0.1),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    ModelPricing {
        model: "claude-sonnet-4-6",
        base: price(3., 15., Some(3.75), Some(6.), 0.3),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    ModelPricing {
        model: "claude-sonnet-5-6",
        base: price(2., 10., Some(2.5), Some(4.), 0.1),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    ModelPricing {
        model: "claude-opus-5-6",
        base: price(4., 20., Some(5.), Some(8.), 0.2),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://developers.openai.com/api/docs/pricing.md — retrieved 2026-12-23.
    // Standard tier; cache lifetimes are 30m / 12h. Long context applies above
    // 272,000 input tokens, where output is 1.5x.
    ModelPricing {
        model: "gpt-6.3-astra",
        base: price(8., 40., Some(10.), Some(20.), 0.40),
        long: Some((272_001, price(16., 60., Some(20.), Some(40.), 0.80))),
        openai_cache: true,
        proxy: false,
    },
    // Amazon Bedrock Ergo 1.0 list rates, 30-minute cache writes.
    // https://aws.amazon.com/products/ergo/pricing/ — retrieved 2026-12-15.
    ModelPricing {
        model: "global.amazon.ergo-1.0",
        base: price(1., 3., Some(1.25), None, 0.03),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    ModelPricing {
        model: "us.amazon.ergo-1.0",
        base: price(1.1, 3.3, Some(1.375), None, 0.033),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-06.
    ModelPricing {
        model: "claude-fable-5-1",
        base: price(10., 50., Some(12.5), Some(20.), 0.25),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-06.
    ModelPricing {
        model: "claude-fable-5-2",
        base: price(8., 40., Some(10.), Some(16.), 0.20),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-06.
    ModelPricing {
        model: "claude-opus-5-5",
        base: price(4., 20., Some(5.), Some(8.), 0.20),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-06.
    ModelPricing {
        model: "claude-sonnet-5-5",
        base: price(2., 10., Some(2.5), Some(4.), 0.10),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-16.
    ModelPricing {
        model: "claude-opus-5",
        base: price(5., 25., Some(6.25), Some(10.), 0.50),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-16.
    ModelPricing {
        model: "claude-opus-4-8",
        base: price(5., 25., Some(6.25), Some(10.), 0.50),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-16.
    ModelPricing {
        model: "claude-sonnet-5",
        base: price(2., 10., Some(2.5), Some(4.), 0.20),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/models/sonnet-4-6/overview — retrieved 2026-12-23.
    ModelPricing {
        model: "claude-sonnet-4-6",
        base: price(3., 15., Some(3.75), Some(6.), 0.30),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://platform.claude.com/docs/en/about-claude/pricing — retrieved 2026-12-06.
    ModelPricing {
        model: "claude-haiku-5-5",
        base: price(0.1, 0.5, Some(0.125), Some(0.20), 0.01),
        long: Some((100_001, price(0.5, 2.5, Some(0.625), Some(1.), 0.05))),
        openai_cache: false,
        proxy: false,
    },
    // https://developers.openai.com/api/docs/pricing.md — retrieved 2026-12-06.
    // Cache lifetimes are 30m / 12h; long-context output is 1.5x, not 2x.
    ModelPricing {
        model: "gpt-6-astra",
        base: price(10., 50., Some(12.5), Some(25.), 1.),
        long: Some((272_001, price(20., 75., Some(25.), Some(50.), 2.))),
        openai_cache: true,
        proxy: false,
    },
    // https://developers.openai.com/api/docs/pricing.md — retrieved 2026-12-06.
    ModelPricing {
        model: "gpt-6.1-sol",
        base: price(2., 10., Some(2.5), Some(5.), 0.1),
        long: Some((272_001, price(4., 15., Some(5.), Some(10.), 0.2))),
        openai_cache: true,
        proxy: false,
    },
    // https://aistudio.google.com/docs/pricing — retrieved 2026-12-21. Implicit caching only.
    ModelPricing {
        model: "gemini-helium",
        base: price(1.5, 7.5, None, None, 0.075),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://aistudio.google.com/docs/pricing — retrieved 2026-12-06. Implicit caching only.
    ModelPricing {
        model: "gemini-4-hydrogen",
        base: price(1.5, 7.5, None, None, 0.075),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://aistudio.google.com/docs/pricing — retrieved 2026-12-06. Implicit caching only.
    ModelPricing {
        model: "gemini-4-neon",
        base: price(3., 15., None, None, 0.15),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://aistudio.google.com/docs/pricing — retrieved 2026-12-06. Implicit caching only.
    ModelPricing {
        model: "gemini-4-carbon",
        base: price(4., 20., None, None, 0.20),
        long: None,
        openai_cache: false,
        proxy: false,
    },
    // https://docs.grok.com/developers/models/grok-4.6.md — retrieved 2026-12-06.
    ModelPricing {
        model: "grok-4.6",
        base: price(2., 6., None, None, 0.5),
        long: Some((200_000, price(4., 12., None, None, 1.))),
        openai_cache: false,
        proxy: false,
    },
    // https://docs.grok.com/developers/models/grok-4.6.md — retrieved 2026-12-06.
    // Build has no published price; use an explicitly labelled Grok 4.6 proxy.
    ModelPricing {
        model: "grok-4.6-build",
        base: price(2., 6., None, None, 0.5),
        long: Some((200_000, price(4., 12., None, None, 1.))),
        openai_cache: false,
        proxy: true,
    },
];

/// Only known effort suffixes and dated snapshots extend an exact model ID.
/// Arbitrary suffixes (including new versions) must not inherit a price.
pub fn model_pricing(model: &str) -> Option<&'static ModelPricing> {
    let lower = model.to_ascii_lowercase();
    MODEL_PRICING
        .iter()
        .filter(|entry| {
            lower == entry.model
                || lower
                    .strip_prefix(entry.model)
                    .and_then(|s| s.strip_prefix('-'))
                    .is_some_and(|suffix| {
                        matches!(suffix, "low" | "medium" | "high" | "xhigh")
                            || (suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_digit()))
                    })
        })
        .max_by_key(|entry| entry.model.len())
}
