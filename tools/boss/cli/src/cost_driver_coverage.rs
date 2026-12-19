//! Per-driver priced share and token-class coverage, shared by
//! `boss cost window` and `boss cost rows`.

use boss_protocol::{DriverUsageCoverage, TokenClassCoverage};

use super::credits::format_unpriced_causes;
use super::{new_dynamic_table, print_table};

/// Floors, so a share short of complete never reads as `100.0%`.
fn format_share(part: u32, whole: u32) -> String {
    format!("{:.1}%", (f64::from(part) * 1000.0 / f64::from(whole)).floor() / 10.0)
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
    for driver in drivers {
        if let Some(causes) = format_unpriced_causes(&driver.unpriced_causes) {
            println!("  {} unpriced: {causes}", driver.driver);
        }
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
}
