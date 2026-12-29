//! Credit-unit rendering helpers for `boss cost` subcommands.
//!
//! Provider credits (such as Kiro credits) are always rendered in their own
//! column or line with credit-only totals. Main, auxiliary and delegated
//! portions stay separate, an unrecorded portion renders as `unknown` (never
//! `0`), and credits are never summed with tokens or dollars.

use boss_protocol::{
    CostCreditTopRow, CostMeasurement, ProviderCreditTotals, RunProviderCredits, TopCostReport, UnpricedCauseCount,
};

use super::driver_coverage::mark_minimum_usd;
use super::{DisplayTz, format_epoch, new_dynamic_table, print_table};

/// Format a credit quantity without truncating small sub-cent credits to zero
/// or emitting trailing decimal noise.
pub(super) fn format_credit_amount(value: f64) -> String {
    if !value.is_finite() {
        return "unknown".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let formatted = format!("{value:.6}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn format_portion_total(label: &str, amount: Option<f64>, runs_with: u32, runs_total: u32) -> String {
    match amount {
        Some(value) if runs_with > 0 && runs_with < runs_total => {
            format!(
                "{label}={} (partial {runs_with}/{runs_total} runs)",
                format_credit_amount(value)
            )
        }
        Some(value) => format!("{label}={}", format_credit_amount(value)),
        None => format!("{label}=unknown"),
    }
}

/// One summary line for one credit unit across a set of runs.
pub(super) fn format_credit_totals_line(totals: &ProviderCreditTotals) -> String {
    let run_word = if totals.runs_with_credits == 1 { "run" } else { "runs" };
    format!(
        "{} ({} {run_word}): {}, {}, {}",
        totals.unit,
        totals.runs_with_credits,
        format_portion_total("main", totals.main, totals.runs_with_main, totals.runs_with_credits),
        format_portion_total(
            "auxiliary",
            totals.auxiliary,
            totals.runs_with_auxiliary,
            totals.runs_with_credits
        ),
        format_portion_total(
            "delegated",
            totals.delegated,
            totals.runs_with_delegated,
            totals.runs_with_credits
        ),
    )
}

/// Compact cell for a `CREDITS` table column on a measurement (bucket, task or
/// execution). Never combines distinct units or blends auxiliary/delegated into
/// `main`.
pub(super) fn format_measurement_credits_cell(m: &CostMeasurement) -> String {
    if m.provider_credits.is_empty() {
        return if m.runs_excluded_credit_billed > 0 {
            "unknown".to_owned()
        } else {
            "—".to_owned()
        };
    }
    m.provider_credits
        .iter()
        .map(format_totals_compact)
        .collect::<Vec<_>>()
        .join("; ")
}

fn format_totals_compact(totals: &ProviderCreditTotals) -> String {
    let main = match totals.main {
        Some(value) if totals.main_partial() => format!(
            "{} (partial {}/{})",
            format_credit_amount(value),
            totals.runs_with_main,
            totals.runs_with_credits
        ),
        Some(value) => format_credit_amount(value),
        None => "main=unknown".to_owned(),
    };
    let mut extras = Vec::new();
    if let Some(aux) = totals.auxiliary {
        let suffix = if totals.auxiliary_partial() {
            format!(" ({}/{})", totals.runs_with_auxiliary, totals.runs_with_credits)
        } else {
            String::new()
        };
        extras.push(format!("aux {}{suffix}", format_credit_amount(aux)));
    }
    if let Some(del) = totals.delegated {
        let suffix = if totals.delegated_partial() {
            format!(" ({}/{})", totals.runs_with_delegated, totals.runs_with_credits)
        } else {
            String::new()
        };
        extras.push(format!("del {}{suffix}", format_credit_amount(del)));
    }
    if extras.is_empty() {
        format!("{main} {}", totals.unit)
    } else {
        format!("{main} {} ({})", totals.unit, extras.join(", "))
    }
}

/// Compact cell for one run's provider credits.
pub(super) fn format_run_credits_cell(credits: Option<&RunProviderCredits>, credit_billed: bool) -> String {
    let Some(credits) = credits else {
        return if credit_billed {
            "unknown".to_owned()
        } else {
            "—".to_owned()
        };
    };
    let main = match credits.main {
        Some(value) => format_credit_amount(value),
        None => "main=unknown".to_owned(),
    };
    let mut extras = Vec::new();
    if let Some(aux) = credits.auxiliary {
        extras.push(format!("aux {}", format_credit_amount(aux)));
    }
    if let Some(del) = credits.delegated {
        extras.push(format!("del {}", format_credit_amount(del)));
    }
    if let Some(basis) = credits.basis.as_deref() {
        extras.push(basis.to_owned());
    }
    if extras.is_empty() {
        format!("{main} {}", credits.unit)
    } else {
        format!("{main} {} ({})", credits.unit, extras.join(", "))
    }
}

pub(super) fn format_unpriced_causes(causes: &[UnpricedCauseCount]) -> Option<String> {
    if causes.is_empty() {
        return None;
    }
    let parts: Vec<String> = causes
        .iter()
        .map(|entry| format!("{} ×{}", entry.cause, entry.runs))
        .collect();
    Some(parts.join(", "))
}

pub(super) fn measurement_has_credits(m: &CostMeasurement) -> bool {
    m.runs_excluded_credit_billed > 0 || !m.provider_credits.is_empty()
}

pub(super) fn measurement_usd_cell(m: &CostMeasurement, format_usd: impl Fn(f64) -> String) -> String {
    let derived: Vec<String> = m.credit_derived_usd.iter().map(|d| d.label()).collect();
    match m.estimated_usd {
        Some(usd) => {
            if derived.is_empty() {
                mark_minimum_usd(format_usd(usd), m)
            } else {
                let derived_usd: f64 = m.credit_derived_usd.iter().map(|d| d.usd).sum();
                if (usd - derived_usd).abs() <= 1e-9 {
                    mark_minimum_usd(format!("derived: {}", derived.join("; ")), m)
                } else {
                    format!(
                        "{} (includes derived: {})",
                        mark_minimum_usd(format_usd(usd), m),
                        derived.join("; ")
                    )
                }
            }
        }
        None => match format_unpriced_causes(&m.unpriced_causes) {
            Some(causes) => format!("— ({causes})"),
            None => "—".to_owned(),
        },
    }
}

/// Separate credit-only ranking table for `boss cost top`.
pub(super) fn print_credit_top_section(report: &TopCostReport, tz: &DisplayTz) {
    if report.credit_rows.is_empty() && report.credit_totals.is_empty() {
        return;
    }
    println!();
    println!("Top credit-billed runs (separate from token ranking):");
    for totals in &report.credit_totals {
        println!("  Total credits: {}", format_credit_totals_line(totals));
    }
    if report.credit_rows.is_empty() {
        return;
    }
    println!();
    let include_usd = report
        .credit_rows
        .iter()
        .any(|row| row.unpriceable_cause.is_some() || row.credit_derived_usd.is_some());
    let mut headers = vec![
        "WORK ITEM",
        "KIND",
        "DRIVER",
        "MODEL",
        "EFFORT VALUE",
        "EFFORT SOURCE",
        "CREDITS",
        "STARTED",
        "STATUS",
    ];
    if include_usd {
        headers.push("USD (EST)");
    }
    let mut table = new_dynamic_table(headers);
    for row in &report.credit_rows {
        let cells = credit_top_row_cells(row, include_usd, tz);
        table.add_row(cells);
    }
    print_table(table);
    if report.credit_rows_truncated {
        println!();
        println!(
            "  (truncated to the top {} — more credit-billed runs exist in this window)",
            report.limit
        );
    }
}

fn credit_top_row_cells(row: &CostCreditTopRow, include_usd: bool, tz: &DisplayTz) -> Vec<String> {
    let label = boss_protocol::short_id_label(row.short_id).unwrap_or_else(|| row.work_item_id.clone());
    let identity = format!("{label}: {}", row.name);
    let started = row
        .started_at_epoch_s
        .map(|e| format_epoch(e, tz))
        .unwrap_or_else(|| "—".to_owned());
    let mut cells = vec![
        identity,
        row.kind.clone(),
        row.driver.clone().unwrap_or_else(|| "—".to_owned()),
        row.model.clone().unwrap_or_else(|| "—".to_owned()),
        super::format_driver_effort(row.effort_value.as_deref()),
        super::format_driver_effort_source(row.effort_source.as_deref()),
        format_run_credits_cell(row.provider_credits.as_ref(), true),
        started,
        row.status.clone(),
    ];
    if include_usd {
        let usd = match (&row.credit_derived_usd, row.unpriceable_cause.as_deref()) {
            (Some(derived), _) => format!("derived: {}", derived.label()),
            (None, Some(cause)) => format!("— ({cause})"),
            (None, None) => "—".to_owned(),
        };
        cells.push(usd);
    }
    cells
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credit_formatting_preserves_small_values_zero_and_unknown_portions() {
        assert_eq!(format_credit_amount(0.0), "0");
        assert_eq!(format_credit_amount(0.0891193294527363), "0.089119");
        assert_eq!(format_credit_amount(0.0058450264013267), "0.005845");
        assert_eq!(format_credit_amount(1.5), "1.5");

        let partial = ProviderCreditTotals::builder()
            .unit("kiro_credit")
            .runs_with_credits(2)
            .main(0.089119)
            .runs_with_main(1)
            .auxiliary(0.018345)
            .runs_with_auxiliary(2)
            .build();
        let line = format_credit_totals_line(&partial);
        assert!(line.contains("kiro_credit (2 runs)"), "{line}");
        assert!(line.contains("main=0.089119 (partial 1/2 runs)"), "{line}");
        assert!(line.contains("auxiliary=0.018345"), "{line}");
        assert!(line.contains("delegated=unknown"), "{line}");
    }

    #[test]
    fn measurement_usd_cell_marks_minimum_when_entire_amount_is_credit_derived() {
        use boss_protocol::CreditUsdDerivation;
        let m = CostMeasurement::builder()
            .runs_total(2)
            .runs_measured(1)
            .runs_unmeasured(0)
            .runs_zero(0)
            .runs_excluded_credit_billed(1)
            .total_tokens(1_000)
            .tokens_partial(false)
            .estimated_usd(0.16)
            .estimated_usd_partial(true)
            .unpriced_tokens(1_000)
            .credit_derived_usd(vec![
                CreditUsdDerivation::builder()
                    .unit("kiro_credit")
                    .credits(4.0)
                    .usd_per_credit(0.04)
                    .usd(0.16)
                    .build(),
            ])
            .build();
        let cell = measurement_usd_cell(&m, |usd| format!("${usd:.2}"));
        assert!(cell.starts_with("≥ derived: "), "expected ≥ marker, got: {cell}");
        assert!(cell.contains("4 credits at $0.04/credit"), "{cell}");
    }
}
