//! Text-mode printers for `boss cost task`, `boss cost window`, and shared
//! measurement summaries and bucket tables.

use super::credits::{
    format_credit_totals_line, format_measurement_credits_cell, format_unpriced_causes, measurement_has_credits,
};
use super::{
    CostBucket, CostMeasurement, DisplayTz, TaskCostReport, WindowCostReport, format_epoch, format_measurement_tokens,
    format_optional_tokens, format_tokens, new_dynamic_table, print_pricing_gaps, print_table,
};

/// USD disclosures shared by cost summary and row formatting.
pub(super) fn format_measurement_usd_summary(m: &CostMeasurement) -> Option<String> {
    let usd = m.estimated_usd?;
    let mut amount = format!("${usd:.2}");
    if let Some(subscription) = m.subscription_estimated_usd {
        amount = format!("{amount} (of which ${subscription:.2} API-equivalent for subscription drivers)");
    }
    let mut notes = m.pricing_notes.clone();
    if m.estimated_usd_partial {
        notes.push("PARTIAL — see pricing gaps".to_owned());
    }
    if m.unsplit_cache_write_runs > 0 {
        notes.push(format!(
            "unsplit_cache_write ×{} — priced at short-retention cache-write rate (Claude 5m / OpenAI 30m)",
            m.unsplit_cache_write_runs
        ));
    }
    if notes.is_empty() {
        Some(format!("{amount} (ESTIMATE, not billing truth)"))
    } else {
        Some(format!("{amount}, {} (ESTIMATE, not billing truth)", notes.join("; ")))
    }
}

pub(super) fn format_top_row_usd(row: &boss_protocol::CostTopRow) -> String {
    let value = match row.estimated_usd {
        Some(value) if row.unsplit_cache_write => format!("${value:.2} (unsplit_cache_write)"),
        Some(value) => format!("${value:.2}"),
        None => "—".to_owned(),
    };
    with_pricing_caveats(value, &row.caveats)
}

pub(super) fn with_pricing_caveats(value: String, caveats: &[boss_protocol::UsageCaveat]) -> String {
    let notes: Vec<_> = caveats
        .iter()
        .filter(|c| {
            matches!(
                c.code.as_str(),
                "context_price_tier" | "model_price_proxy" | "subscription_estimate" | "unreported_cache_write"
            )
        })
        .filter_map(|c| c.detail.as_deref())
        .collect();
    if notes.is_empty() {
        value
    } else {
        format!("{value} ({})", notes.join("; "))
    }
}

pub(super) fn format_unpriced_share(unpriced: i64, total: i64) -> String {
    let share = if total > 0 {
        100.0 * unpriced as f64 / total as f64
    } else {
        0.0
    };
    format!(
        "Unpriced tokens: {} / {} ({share:.1}% of recorded tokens; unknown counts excluded)",
        format_tokens(unpriced),
        format_tokens(total)
    )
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
    if let Some(unpriced) = m.unpriced_tokens {
        println!("  {}", format_unpriced_share(unpriced, m.total_tokens));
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
    print_cost_buckets(
        "BY DRIVER EFFORT",
        &report.by_effort_value,
        Some(
            "the resolved effort the driver was launched with; `none` means the driver has no effort knob and `unknown` means the launch value was not recorded.",
        ),
    );
    print_cost_buckets(
        "BY DRIVER EFFORT SOURCE",
        &report.by_effort_source,
        Some("which launch-time resolution path selected the driver effort."),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_disclosures_and_unpriced_share_are_visible() {
        assert_eq!(
            format_unpriced_share(25, 100),
            "Unpriced tokens: 25 / 100 (25.0% of recorded tokens; unknown counts excluded)"
        );
        assert!(format_unpriced_share(0, 0).contains("0.0%"));
        assert!(format_unpriced_share(100, 100).contains("100.0%"));
        let caveats = vec![
            boss_protocol::UsageCaveat {
                code: "subscription_estimate".into(),
                detail: Some("API-equivalent estimate (subscription driver)".into()),
            },
            boss_protocol::UsageCaveat {
                code: "model_price_proxy".into(),
                detail: Some("grok-4.6 list-price proxy".into()),
            },
        ];
        let cell = with_pricing_caveats("$2.00".into(), &caveats);
        assert!(cell.contains("API-equivalent estimate (subscription driver)"));
        assert!(cell.contains("grok-4.6 list-price proxy"));

        let mut blended = CostMeasurement::builder()
            .estimated_usd_partial(false)
            .runs_measured(1)
            .runs_total(1)
            .runs_unmeasured(0)
            .runs_zero(0)
            .total_tokens(1)
            .build();
        blended.estimated_usd = Some(23.60);
        blended.subscription_estimated_usd = Some(10.00);
        assert_eq!(
            format_measurement_usd_summary(&blended).as_deref(),
            Some("$23.60 (of which $10.00 API-equivalent for subscription drivers) (ESTIMATE, not billing truth)")
        );
    }
}
