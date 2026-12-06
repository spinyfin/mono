//! Credit-unit rendering helpers for `boss cost` subcommands.
//!
//! Provider credits (such as Kiro credits) are always rendered in their own
//! column or line with credit-only totals. Main, auxiliary and delegated
//! portions stay separate, an unrecorded portion renders as `unknown` (never
//! `0`), and credits are never summed with tokens or dollars.

use boss_protocol::{
    CostCreditTopRow, CostMeasurement, ProviderCreditTotals, RunProviderCredits, TaskCostReport, TopCostReport,
    UnpricedCauseCount, WindowCostReport,
};

use super::{
    CostBucket, DisplayTz, format_epoch, format_measurement_tokens, format_measurement_usd_summary,
    format_optional_tokens, format_tokens, new_dynamic_table, print_pricing_gaps, print_table,
};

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
    match m.estimated_usd {
        Some(usd) if m.estimated_usd_partial => format!("{} (partial)", format_usd(usd)),
        Some(usd) => format_usd(usd),
        None => match format_unpriced_causes(&m.unpriced_causes) {
            Some(causes) => format!("— ({causes})"),
            None => "—".to_owned(),
        },
    }
}

/// Shared headline summary for `boss cost task`, `boss cost window`, and
/// `boss cost rows`. Keeps credit-only totals and unpriced causes separate from
/// token totals and USD estimates.
pub(super) fn print_measurement_summary(m: &CostMeasurement) {
    if m.runs_measured == 0 && m.runs_unmeasured == 0 && m.runs_excluded_credit_billed > 0 {
        println!(
            "  Total tokens: excluded — all {} run(s) here are credit-billed (not counted as zero tokens)",
            m.runs_excluded_credit_billed,
        );
    } else if m.runs_measured == 0 && m.runs_unmeasured > 0 {
        println!(
            "  Total tokens: unknown — none of the {} token-eligible run(s) here have recorded token data",
            m.runs_unmeasured
        );
    } else {
        println!("  Total tokens: {}", format_tokens(m.total_tokens));
        println!(
            "    input={} output={} cache_write={} cache_read={}",
            format_optional_tokens(m.input_tokens),
            format_optional_tokens(m.output_tokens),
            format_optional_tokens(m.cache_creation_tokens),
            format_optional_tokens(m.cache_read_tokens),
        );
    }
    if m.tokens_partial {
        println!("  Token totals are a lower bound; unknown categories are not counted.");
    }
    for reason in &m.usage_unavailable {
        println!("  usage_unavailable: {reason}");
    }
    if m.runs_excluded_credit_billed > 0 {
        println!(
            "  Runs: {} measured, {} unmeasured (no token data recorded), {} recorded zero, {} credit-billed (left out of token totals)",
            m.runs_measured, m.runs_unmeasured, m.runs_zero, m.runs_excluded_credit_billed,
        );
    } else {
        println!(
            "  Runs: {} measured, {} unmeasured (no token data recorded), {} recorded zero",
            m.runs_measured, m.runs_unmeasured, m.runs_zero,
        );
    }
    if !m.provider_credits.is_empty() {
        println!("  Provider credits (separate from tokens and USD):");
        for totals in &m.provider_credits {
            println!("    {}", format_credit_totals_line(totals));
        }
    } else if m.runs_excluded_credit_billed > 0 {
        println!(
            "  Provider credits: unknown — none of the {} credit-billed run(s) recorded credit data",
            m.runs_excluded_credit_billed
        );
    }
    if let Some(summary) = format_measurement_usd_summary(m) {
        println!("  Estimated cost: {summary}");
        if let Some(causes) = format_unpriced_causes(&m.unpriced_causes) {
            println!("  USD estimate leaves out unpriced runs: {causes}");
        }
    } else if let Some(causes) = format_unpriced_causes(&m.unpriced_causes) {
        println!("  Estimated cost: unpriced ({causes})");
    }
}

pub(super) fn print_task_cost_report(report: &TaskCostReport, tz: &DisplayTz) {
    let label = boss_protocol::short_id_label(report.short_id).unwrap_or_else(|| report.work_item_id.clone());
    println!("Cost for {label}: {}", report.name);
    println!(
        "Generated {} ({})",
        format_epoch(report.generated_at_epoch_s, tz),
        tz.label
    );
    println!();
    print_measurement_summary(&report.overall);
    print_pricing_gaps(&report.pricing_gaps);

    if report.by_execution.is_empty() {
        println!();
        println!("  No executions recorded for this work item yet.");
        return;
    }
    println!();
    let show_credits = report
        .by_execution
        .iter()
        .any(|row| measurement_has_credits(&row.measurement));
    let mut headers = vec![
        "EXECUTION",
        "KIND",
        "STATUS",
        "MODEL(S)",
        "TOKENS",
        "MEASURED",
        "UNMEASURED",
    ];
    if show_credits {
        headers.push("CREDITS");
    }
    let mut table = new_dynamic_table(headers);
    for row in &report.by_execution {
        let models = if row.models.is_empty() {
            "—".to_owned()
        } else {
            row.models.join(", ")
        };
        let mut cells = vec![
            row.execution_id.clone(),
            row.kind.clone(),
            row.status.clone(),
            models,
            format_measurement_tokens(&row.measurement),
            row.measurement.runs_measured.to_string(),
            row.measurement.runs_unmeasured.to_string(),
        ];
        if show_credits {
            cells.push(format_measurement_credits_cell(&row.measurement));
        }
        table.add_row(cells);
    }
    print_table(table);
}

pub(super) fn print_cost_buckets(title: &str, buckets: &[CostBucket], caveat: Option<&str>) {
    println!();
    println!("{title}:");
    if let Some(caveat) = caveat {
        println!("  NOTE: {caveat}");
    }
    if buckets.is_empty() {
        println!("  (no runs)");
        return;
    }
    let show_credits = buckets
        .iter()
        .any(|bucket| measurement_has_credits(&bucket.measurement));
    let mut headers = vec!["LABEL", "TOKENS", "MEASURED", "UNMEASURED", "ZERO"];
    if show_credits {
        headers.push("CREDITS");
    }
    let mut table = new_dynamic_table(headers);
    for bucket in buckets {
        let mut cells = vec![
            bucket.label.clone(),
            format_measurement_tokens(&bucket.measurement),
            bucket.measurement.runs_measured.to_string(),
            bucket.measurement.runs_unmeasured.to_string(),
            bucket.measurement.runs_zero.to_string(),
        ];
        if show_credits {
            cells.push(format_measurement_credits_cell(&bucket.measurement));
        }
        table.add_row(cells);
    }
    print_table(table);
}

pub(super) fn print_window_cost_report(report: &WindowCostReport, tz: &DisplayTz) {
    println!(
        "Cost from {} to {} ({})",
        format_epoch(report.since_epoch_s, tz),
        format_epoch(report.until_epoch_s, tz),
        tz.label,
    );
    if report.spans_capture_boundary {
        println!();
        println!(
            "  WARNING: this window starts before per-run token capture began ({}). Runs before that \
             instant have no recorded tokens and are excluded from every total below — these figures \
             are a FLOOR on the window's real spend, not a complete total.",
            format_epoch(report.capture_start_epoch_s, tz),
        );
    } else if report.overall.runs_unmeasured > 0 {
        println!();
        println!(
            "  WARNING: {} run(s) in this window have no recorded tokens and are excluded from every \
             total below — these figures are a FLOOR on the window's real spend, not a complete total.",
            report.overall.runs_unmeasured,
        );
    }
    println!();
    print_measurement_summary(&report.overall);
    print_pricing_gaps(&report.pricing_gaps);

    print_cost_buckets("BY DRIVER", &report.by_driver, None);
    print_cost_buckets("BY EXECUTION KIND", &report.by_kind, None);
    print_cost_buckets("BY MODEL", &report.by_model, None);
    print_cost_buckets(
        "BY REASONING MODE",
        &report.by_reasoning,
        Some(
            "these labels reflect each work item's current setting, not necessarily the setting in force when a run executed.",
        ),
    );
    print_cost_buckets(
        "BY EFFORT LEVEL",
        &report.by_effort_level,
        Some(
            "these labels reflect each work item's current setting, not necessarily the setting in force when a run executed.",
        ),
    );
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
    let include_usd = report.credit_rows.iter().any(|row| row.unpriceable_cause.is_some());
    let mut headers = vec!["WORK ITEM", "KIND", "DRIVER", "MODEL", "CREDITS", "STARTED", "STATUS"];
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
        format_run_credits_cell(row.provider_credits.as_ref(), true),
        started,
        row.status.clone(),
    ];
    if include_usd {
        let usd = match row.unpriceable_cause.as_deref() {
            Some(cause) => format!("— ({cause})"),
            None => "—".to_owned(),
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
}
