//! Per-driver priced share, token-class coverage and unpriced models, shared
//! by the `boss cost` reports, and the mark for a dollar total that leaves
//! unpriced usage out.

use boss_protocol::{CostMeasurement, DriverUsageCoverage, TokenClassCoverage, UnpricedModelUsage};

use super::credits::format_unpriced_causes;
use super::{format_tokens, new_dynamic_table, print_table};

/// Floors, so a share short of complete never reads as `100.0%`.
fn format_share(part: u32, whole: u32) -> String {
    format!("{:.1}%", (f64::from(part) * 1000.0 / f64::from(whole)).floor() / 10.0)
}

/// A share of tokens from 0 to 1. A nonzero share never reads as `0.0%`, and
/// one short of everything never reads as `100.0%`.
pub(super) fn format_token_share(share: f64) -> String {
    let tenths = share * 1000.0;
    if tenths > 0.0 && tenths < 1.0 {
        "<0.1%".to_owned()
    } else {
        format!("{:.1}%", (tenths + 1e-9).floor() / 10.0)
    }
}

/// Marks `amount` as a minimum when `m` has runs the dollar total leaves out
/// for want of a price, naming the share of tokens they used.
pub(super) fn mark_minimum_usd(amount: String, m: &CostMeasurement) -> String {
    if !m.estimated_usd_partial {
        return amount;
    }
    match m.unpriced_tokens.filter(|_| m.total_tokens > 0) {
        Some(unpriced) => format!(
            "≥ {amount} (excl. {} of tokens)",
            format_token_share(unpriced as f64 / m.total_tokens as f64)
        ),
        None => format!("≥ {amount}"),
    }
}

fn unpriced_model_line(driver: &str, usage: &UnpricedModelUsage) -> String {
    let model = match usage.model.as_deref() {
        Some(boss_protocol::MIXED_MODEL_SENTINEL) => "<mixed> (several models in one run)",
        Some(model) => model,
        None => "(no model recorded)",
    };
    let share = usage
        .token_share
        .map(|share| format!(", {} of {driver} tokens", format_token_share(share)))
        .unwrap_or_default();
    format!(
        "      {model}: {} run(s), {} tokens{share}",
        usage.runs,
        format_tokens(usage.tokens)
    )
}

/// Why each driver's unpriced runs have no price, and under each reason the
/// recorded models, largest token share first. Empty when every run is priced.
pub(super) fn unpriced_lines(drivers: &[DriverUsageCoverage]) -> Vec<String> {
    let mut lines = Vec::new();
    for driver in drivers {
        let Some(causes) = format_unpriced_causes(&driver.unpriced_causes) else {
            continue;
        };
        lines.push(format!("  {} unpriced: {causes}", driver.driver));
        // The engine lists models by token share, so reasons come out in the
        // order of their largest model. An older engine sends no models.
        let mut reasons: Vec<&str> = Vec::new();
        for usage in &driver.unpriced_models {
            if !reasons.contains(&usage.cause.as_str()) {
                reasons.push(&usage.cause);
            }
        }
        for reason in reasons {
            lines.push(format!("    {reason}:"));
            lines.extend(
                driver
                    .unpriced_models
                    .iter()
                    .filter(|usage| usage.cause == reason)
                    .map(|usage| unpriced_model_line(&driver.driver, usage)),
            );
        }
    }
    lines
}

fn priced_cell(driver: &DriverUsageCoverage) -> String {
    let token_billed = driver.runs_priced + driver.runs_unpriced;
    if token_billed > 0 {
        format!(
            "{} ({}/{token_billed})",
            format_share(driver.runs_priced, token_billed),
            driver.runs_priced
        )
    } else if driver.runs_credit_billed > 0 {
        "credit-billed".to_owned()
    } else {
        "unknown".to_owned()
    }
}

fn class_cell(driver: &DriverUsageCoverage, class: &str) -> String {
    let Some(TokenClassCoverage {
        measured,
        not_provided,
        missing,
        ..
    }) = driver.classes.iter().find(|coverage| coverage.class == class)
    else {
        return "-".to_owned();
    };
    let expected = measured + missing;
    match (expected, not_provided) {
        (0, 0) => "-".to_owned(),
        (0, _) => "not provided".to_owned(),
        (_, 0) => format_share(*measured, expected),
        _ => format!("{} ({not_provided} not provided)", format_share(*measured, expected)),
    }
}

fn driver_coverage_rows(drivers: &[DriverUsageCoverage]) -> Vec<Vec<String>> {
    drivers
        .iter()
        .map(|driver| {
            vec![
                driver.driver.clone(),
                driver.runs_total.to_string(),
                priced_cell(driver),
                class_cell(driver, "input"),
                class_cell(driver, "output"),
                class_cell(driver, "cache_creation"),
                class_cell(driver, "cache_read"),
                driver.runs_unmeasured.to_string(),
                driver.runs_credit_billed.to_string(),
                driver.runs_never_launched.to_string(),
            ]
        })
        .collect()
}

/// Prints nothing when no driver ran, or when an older engine sent no coverage.
pub(super) fn print_driver_coverage(drivers: &[DriverUsageCoverage]) {
    if drivers.is_empty() {
        return;
    }
    println!();
    println!("COVERAGE BY DRIVER:");
    println!(
        "  NOTE: PRICED is the share of token-measured runs with a list price. Class columns are the share of runs that \
         reported the class, among those whose driver provides it; `not provided` is a limit of the driver, not a gap."
    );
    let mut table = new_dynamic_table(vec![
        "DRIVER",
        "RUNS",
        "PRICED",
        "INPUT",
        "OUTPUT",
        "CACHE WRITE",
        "CACHE READ",
        "UNMEASURED",
        "CREDIT-BILLED",
        "NEVER LAUNCHED",
    ]);
    for row in driver_coverage_rows(drivers) {
        table.add_row(row);
    }
    print_table(table);
    for line in unpriced_lines(drivers) {
        println!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(name: &str, measured: u32, not_provided: u32, missing: u32) -> TokenClassCoverage {
        TokenClassCoverage {
            class: name.to_owned(),
            measured,
            not_provided,
            missing,
        }
    }

    #[test]
    fn separates_driver_limits_from_gaps_and_credit_billing_from_unpriced() {
        let grok = DriverUsageCoverage::builder()
            .driver("grok")
            .runs_total(2003)
            .runs_measured(2000)
            .runs_priced(1999)
            .runs_unpriced(1)
            .runs_unmeasured(3)
            .classes(vec![
                class("input", 2000, 0, 3),
                class("output", 2000, 0, 0),
                class("cache_creation", 0, 2000, 3),
                class("cache_read", 0, 2000, 0),
            ])
            .build();
        let kiro = DriverUsageCoverage::builder()
            .driver("kiro")
            .runs_total(4)
            .runs_credit_billed(4)
            .build();
        let rows = driver_coverage_rows(&[grok, kiro]);
        // 1999 of 2000 must not round up to complete.
        assert_eq!(rows[0][2], "99.9% (1999/2000)");
        assert_eq!(rows[0][3], "99.8%");
        assert_eq!(rows[0][4], "100.0%");
        assert_eq!(rows[0][5], "0.0% (2000 not provided)");
        assert_eq!(rows[0][6], "not provided");
        assert_eq!(rows[1][2], "credit-billed");
        assert_eq!(rows[1][3], "-");
    }

    fn unpriced(cause: &str, model: Option<&str>, runs: u32, tokens: i64, share: f64) -> UnpricedModelUsage {
        UnpricedModelUsage {
            cause: cause.to_owned(),
            model: model.map(str::to_owned),
            runs,
            tokens,
            token_share: Some(share),
        }
    }

    fn driver(name: &str, models: Vec<UnpricedModelUsage>) -> DriverUsageCoverage {
        let causes = models
            .iter()
            .map(|usage| boss_protocol::UnpricedCauseCount {
                cause: usage.cause.clone(),
                runs: usage.runs,
            })
            .collect();
        DriverUsageCoverage::builder()
            .driver(name)
            .runs_total(100)
            .unpriced_causes(causes)
            .unpriced_models(models)
            .build()
    }

    #[test]
    fn several_unpriced_models_are_named_under_their_reason_in_share_order() {
        let claude = driver(
            "claude",
            vec![
                unpriced("unknown_model", Some("claude-large-9"), 4, 9_000, 0.09),
                unpriced("model_mixed", Some("<mixed>"), 2, 500, 0.005),
                unpriced("unknown_model", Some("claude-small-9"), 70, 40, 0.0004),
            ],
        );
        assert_eq!(
            unpriced_lines(&[claude])[1..],
            [
                "    unknown_model:",
                "      claude-large-9: 4 run(s), 9,000 tokens, 9.0% of claude tokens",
                "      claude-small-9: 70 run(s), 40 tokens, <0.1% of claude tokens",
                "    model_mixed:",
                "      <mixed> (several models in one run): 2 run(s), 500 tokens, 0.5% of claude tokens",
            ]
        );
    }

    #[test]
    fn one_none_and_all_unpriced() {
        let one = driver("codex", vec![unpriced("unknown_model", Some("gpt-new-9"), 1, 25, 0.25)]);
        let priced = driver("claude", Vec::new());
        let everything = driver("grok", vec![unpriced("model_not_recorded", None, 3, 60, 1.0)]);
        assert!(unpriced_lines(std::slice::from_ref(&priced)).is_empty());
        assert_eq!(
            unpriced_lines(&[one, priced, everything]),
            [
                "  codex unpriced: unknown_model ×1",
                "    unknown_model:",
                "      gpt-new-9: 1 run(s), 25 tokens, 25.0% of codex tokens",
                "  grok unpriced: model_not_recorded ×3",
                "    model_not_recorded:",
                "      (no model recorded): 3 run(s), 60 tokens, 100.0% of grok tokens",
            ]
        );
    }

    #[test]
    fn a_total_leaving_unpriced_usage_out_is_a_minimum_with_the_excluded_share() {
        let mut m = CostMeasurement::builder()
            .estimated_usd_partial(false)
            .runs_measured(2)
            .runs_total(2)
            .runs_unmeasured(0)
            .runs_zero(0)
            .total_tokens(100_000)
            .build();
        assert_eq!(mark_minimum_usd("$2.00".into(), &m), "$2.00");
        m.estimated_usd_partial = true;
        m.unpriced_tokens = Some(3_990);
        assert_eq!(mark_minimum_usd("$2.00".into(), &m), "≥ $2.00 (excl. 3.9% of tokens)");
        // Nearly everything unpriced must not round up to all of it.
        m.unpriced_tokens = Some(99_999);
        assert_eq!(mark_minimum_usd("$2.00".into(), &m), "≥ $2.00 (excl. 99.9% of tokens)");
    }
}
