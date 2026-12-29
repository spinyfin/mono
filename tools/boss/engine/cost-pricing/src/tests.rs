use super::*;
use boss_usage_report::{RunTokens, UsdOutcome, price_run_tokens};

#[test]
fn kiro_rate_string_matches_numeric_default() {
    let parsed: f64 = KIRO_USD_PER_CREDIT_STR.parse().expect("valid decimal string");
    assert!((parsed - KIRO_USD_PER_CREDIT).abs() < f64::EPSILON);
}

fn tokens(prompt: Option<i64>) -> PricedTokens {
    PricedTokens::builder()
        .input(1_000_000)
        .output(1_000_000)
        .cache_creation(0)
        .cache_read(1_000_000)
        .maybe_prompt_tokens(prompt)
        .build()
}

#[test]
fn ergo_prices_all_four_classes_as_metered_usage_without_a_lifetime_proxy() {
    for (model, expected) in [("global.amazon.ergo-1.0", 3.1), ("us.amazon.ergo-1.0", 3.41)] {
        let outcome = price_run_tokens(
            Some("bedrock"),
            RunTokens {
                input: Some(2_000_000),
                output: Some(100_000),
                cache_creation: Some(400_000),
                cache_read: Some(10_000_000),
            },
            Some(model),
            None,
            None,
            None,
            Some(&RateTableUsdEstimator),
        );
        let UsdOutcome::Estimate {
            usd,
            unsplit_cache_write,
            notes,
            ..
        } = outcome
        else {
            panic!("Ergo's complete usage must be priceable: {outcome:?}");
        };
        assert!((usd - expected).abs() < 1e-9);
        assert!(!unsplit_cache_write);
        assert!(!notes.subscription);
        assert!(notes.proxy.is_none());
        assert!(notes.metered.unwrap().contains("30-minute"));
    }
    assert!(price_for_model("global.amazon.ergo-1.1").is_none());
}

#[test]
fn established_model_rates_price_known_usage() {
    let cases = [
        ("claude-fable-5-1", 10., 50., Some(12.5), Some(20.), 0.25),
        ("claude-fable-5-2", 8., 40., Some(10.), Some(16.), 0.20),
        ("claude-opus-5-5", 4., 20., Some(5.), Some(8.), 0.20),
        ("claude-sonnet-5-5", 2., 10., Some(2.5), Some(4.), 0.10),
        ("claude-opus-5", 5., 25., Some(6.25), Some(10.), 0.5),
        ("claude-opus-4-8", 5., 25., Some(6.25), Some(10.), 0.5),
        ("claude-sonnet-5", 2., 10., Some(2.5), Some(4.), 0.2),
        ("claude-haiku-5-5", 0.1, 0.5, Some(0.125), Some(0.2), 0.01),
        ("claude-haiku-4-5", 1., 5., Some(1.25), Some(2.), 0.10),
        ("claude-sonnet-4-6", 3., 15., Some(3.75), Some(6.), 0.30),
        ("claude-sonnet-5-6", 2., 10., Some(2.5), Some(4.), 0.10),
        ("claude-opus-5-6", 4., 20., Some(5.), Some(8.), 0.20),
        ("gpt-6.3-astra", 8., 40., Some(10.), Some(20.), 0.40),
        ("gpt-6-astra", 10., 50., Some(12.5), Some(25.), 1.),
        ("gpt-6.1-sol", 2., 10., Some(2.5), Some(5.), 0.1),
        ("gemini-helium", 1.5, 7.5, None, None, 0.075),
        ("gemini-4-hydrogen", 1.5, 7.5, None, None, 0.075),
        ("gemini-4-neon", 3., 15., None, None, 0.15),
        ("gemini-4-carbon", 4., 20., None, None, 0.2),
        ("grok-4.6", 2., 6., None, None, 0.5),
        ("grok-4.6-build", 2., 6., None, None, 0.5),
    ];
    for (model, input, output, cache_write, cache_write_long, read) in cases {
        assert_eq!(
            price_for_model(model),
            Some(ModelPriceUsdPerMillion {
                input,
                output,
                cache_write,
                cache_write_long,
                cache_read: Some(read)
            }),
            "{model}"
        );
        let est = RateTableUsdEstimator.estimate_usd(model, tokens(None)).unwrap();
        assert!((est - input - output - read).abs() < 1e-9, "{model}: {est}");
    }
}

#[test]
fn matching_is_version_specific_and_independent_of_table_order() {
    assert_eq!(price_for_model("CLAUDE-FABLE-5-1").unwrap().input, 10.);
    assert_eq!(price_for_model("claude-fable-5-2-20261101").unwrap().input, 8.);
    assert!(model_pricing("grok-4.6-build").unwrap().proxy);
    assert_eq!(
        price_for_model("claude-haiku-4-5-20251001"),
        price_for_model("claude-haiku-4-5")
    );
    assert!(price_for_model("claude-haiku-4-5-20251001").is_some());
    for suffix in ["low", "medium", "high", "xhigh"] {
        assert_eq!(
            price_for_model(&format!("gemini-helium-{suffix}")),
            price_for_model("gemini-helium")
        );
        assert_eq!(
            price_for_model(&format!("gemini-4-neon-{suffix}")),
            price_for_model("gemini-4-neon")
        );
    }
    for model in [
        "fable",
        "claude-fable-5-3",
        "claude-opus-6",
        "claude-haiku-4-6",
        "claude-haiku-4-5-2025100",
        "claude-fable-5-20",
        "gpt-6-astra-law",
        "prefix-gpt-6-astra",
        "grok-4.6-build-2",
        "<synthetic>",
        "",
    ] {
        assert!(price_for_model(model).is_none(), "{model}");
    }
}

#[test]
fn context_tier_boundaries_and_missing_prompt_are_explicit() {
    for (model, boundary, base, long) in [
        ("gpt-6-astra", 272_001, 61., 97.),
        ("gpt-6.1-sol", 272_001, 12.1, 19.2),
        ("gpt-6.3-astra", 272_001, 48.4, 76.8),
        ("claude-haiku-5-5", 100_001, 0.61, 3.05),
        ("grok-4.6", 200_000, 8.5, 17.),
        ("grok-4.6-build", 200_000, 8.5, 17.),
    ] {
        for (prompt, expected) in [
            (None, base),
            (Some(boundary - 1), base),
            (Some(boundary), long),
            (Some(boundary + 1), long),
        ] {
            let est = RateTableUsdEstimator
                .estimate_usd_detailed(model, tokens(prompt))
                .unwrap();
            assert!((est.usd - expected).abs() < 1e-9, "{model} {prompt:?}: {}", est.usd);
            assert_eq!(est.notes.context.unwrap().contains("not recorded"), prompt.is_none());
        }
    }
}

#[test]
fn cache_lifetimes_are_not_conflated_across_providers() {
    let mut t = tokens(Some(0));
    t.cache_creation = 1_000_000;
    t.cache_creation_5m = Some(400_000);
    t.cache_creation_1h = Some(600_000);
    let haiku = RateTableUsdEstimator
        .estimate_usd_detailed("claude-haiku-5-5", t)
        .unwrap();
    assert!((haiku.usd - 0.78).abs() < 1e-9);
    assert!(!haiku.unsplit_cache_write);
    let codex = RateTableUsdEstimator.estimate_usd_detailed("gpt-6.1-sol", t).unwrap();
    assert!((codex.usd - 14.6).abs() < 1e-9);
    assert!(codex.unsplit_cache_write);
    assert!(RateTableUsdEstimator.estimate_usd("gemini-helium", t).is_none());
    assert!(RateTableUsdEstimator.estimate_usd("gemini-4-neon", t).is_none());
    t.cache_creation_5m = None;
    let haiku = RateTableUsdEstimator
        .estimate_usd_detailed("claude-haiku-5-5", t)
        .unwrap();
    assert!((haiku.usd - 0.735).abs() < 1e-9);
    assert!(haiku.unsplit_cache_write);
}

#[test]
fn subscription_estimates_and_build_proxy_are_labelled() {
    for (driver, model, proxy, undercount) in [
        ("grok", "grok-4.6-build", true, false),
        ("agy", "gemini-helium-high", false, false),
        ("agy", "gemini-4-neon-high", false, false),
        ("agy-3p", "claude-sonnet-5-5", false, true),
    ] {
        let outcome = price_run_tokens(
            Some(driver),
            RunTokens {
                input: Some(1_000_000),
                output: Some(0),
                cache_creation: None,
                cache_read: Some(0),
            },
            Some(model),
            None,
            None,
            None,
            Some(&RateTableUsdEstimator),
        );
        let UsdOutcome::Estimate { notes, .. } = outcome else {
            panic!("{model}: {outcome:?}")
        };
        assert!(notes.subscription);
        assert_eq!(notes.proxy.is_some(), proxy);
        assert!(
            notes
                .iter()
                .any(|(_, detail)| detail == "API-equivalent estimate (subscription driver)")
        );
        let write_note = notes.unreported_cache_write.expect(model);
        assert_eq!(
            write_note.contains("may undercount"),
            undercount,
            "{model}: {write_note}"
        );
    }
}

#[test]
fn pricing_table_as_of_is_at_least_every_retrieved_date_comment() {
    let src = include_str!("table.rs");
    let mut checked = 0usize;
    for line in src.lines() {
        let trimmed = line.trim_start();
        if !trimmed.starts_with("//") {
            continue;
        }
        if let Some((_, rest)) = trimmed.split_once("retrieved ") {
            let date = rest
                .get(..10)
                .unwrap_or_else(|| panic!("malformed retrieved date on line: {line}"));
            assert!(
                date <= PRICING_TABLE_AS_OF,
                "retrieved date {date} is newer than PRICING_TABLE_AS_OF ({PRICING_TABLE_AS_OF}); bump PRICING_TABLE_AS_OF when updating MODEL_PRICING"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "expected at least one retrieved YYYY-MM-DD source comment");
}
