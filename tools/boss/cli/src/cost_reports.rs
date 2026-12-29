//! Text-mode printers for `boss cost task`, `boss cost window`, and shared
//! measurement summaries and bucket tables.

use boss_protocol::{RoundTokens, ToolClassBreakdown};

use super::credits::{
    format_credit_totals_line, format_measurement_credits_cell, format_unpriced_causes, measurement_has_credits,
};
use super::driver_coverage::{mark_minimum_usd, print_driver_coverage};
use super::{
    CostBucket, CostMeasurement, DisplayTz, TaskCostReport, WindowCostReport, format_epoch, format_measurement_tokens,
    format_optional_tokens, format_tokens, new_dynamic_table, print_pricing_gaps, print_table,
};

/// USD disclosures shared by cost summary and row formatting.
pub(super) fn format_measurement_usd_summary(m: &CostMeasurement) -> Option<String> {
    let usd = m.estimated_usd?;
    let mut amount = mark_minimum_usd(format!("${usd:.2}"), m);
    if let Some(subscription) = m.subscription_estimated_usd {
        amount = format!("{amount} (of which ${subscription:.2} API-equivalent for subscription drivers)");
    }
    let mut notes = m.pricing_notes.clone();
    for derivation in &m.credit_derived_usd {
        notes.push(format!("derived: {}", derivation.label()));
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
pub(crate) fn print_measurement_summary(m: &CostMeasurement) {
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

    print_cost_buckets(
        "BY PR OUTCOME",
        &report.by_pr_outcome,
        Some("current stored PR state; open means a live task with no recorded terminal observation"),
    );
    print_cost_buckets("BY DRIVER", &report.by_driver, None);
    print_driver_coverage(&report.driver_coverage);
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
    print_tool_class_section(&report.by_tool_class);
}

/// Label, tokens and share of the total, largest tool class first, then the
/// rounds no call caused and the tokens tied to no round. Empty when the runs
/// recorded no tokens.
fn tool_class_rows(breakdown: &ToolClassBreakdown) -> Vec<(String, RoundTokens, f64)> {
    let total = breakdown.total_tokens();
    if total == 0 {
        return Vec::new();
    }
    let mut classes: Vec<(String, RoundTokens)> = breakdown
        .by_class
        .iter()
        .map(|(class, tokens)| (class.to_string(), *tokens))
        .collect();
    classes.sort_by_key(|(_, tokens)| std::cmp::Reverse(tokens.total()));
    classes.push(("no tool call".to_owned(), breakdown.no_tool_call));
    classes.push(("unattributed".to_owned(), breakdown.unattributed));
    classes
        .into_iter()
        .filter(|(_, tokens)| tokens.total() > 0)
        .map(|(label, tokens)| (label, tokens, tokens.total() as f64 * 100.0 / total as f64))
        .collect()
}

/// One line for a group of runs.
pub(super) fn format_tool_class_tokens(breakdown: &ToolClassBreakdown) -> String {
    let rows = tool_class_rows(breakdown);
    if rows.is_empty() {
        return "unknown".to_owned();
    }
    let parts: Vec<String> = rows
        .iter()
        .map(|(label, tokens, share)| format!("{label} {} ({share:.1}%)", format_tokens(tokens.total())))
        .collect();
    format!("{}; {}", parts.join(", "), format_attributed_runs(breakdown))
}

fn format_attributed_runs(breakdown: &ToolClassBreakdown) -> String {
    format!(
        "{} of {} measured runs attributed",
        breakdown.runs_attributed,
        breakdown.runs_attributed + breakdown.runs_unattributed,
    )
}

fn print_tool_class_section(breakdown: &ToolClassBreakdown) {
    println!();
    println!("BY TOOL CLASS:");
    println!("  NOTE: each model round is charged to the tool call it answers; `unattributed` is never spread.");
    let rows = tool_class_rows(breakdown);
    if rows.is_empty() {
        println!("  (no recorded tokens)");
        return;
    }
    println!("  {}", format_attributed_runs(breakdown));
    let mut table = new_dynamic_table(vec!["LABEL", "TOKENS", "SHARE", "ROUNDS", "CACHE READ"]);
    for (label, tokens, share) in rows {
        table.add_row(vec![
            label,
            format_tokens(tokens.total()),
            format!("{share:.1}%"),
            format_tokens(tokens.rounds),
            format_tokens(tokens.cache_read),
        ]);
    }
    print_table(table);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use boss_protocol::ToolCallClass;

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

    fn cached(cache_read: i64) -> RoundTokens {
        RoundTokens {
            rounds: 1,
            cache_read,
            ..Default::default()
        }
    }

    #[test]
    fn the_tool_class_line_ranks_classes_and_names_what_was_not_attributed() {
        let breakdown = ToolClassBreakdown {
            by_class: BTreeMap::from([(ToolCallClass::Edit, cached(100)), (ToolCallClass::Poll, cached(5_000))]),
            no_tool_call: RoundTokens::default(),
            unattributed: cached(4_900),
            runs_attributed: 2,
            runs_unattributed: 1,
        };
        assert_eq!(
            format_tool_class_tokens(&breakdown),
            "poll 5,000 (50.0%), edit 100 (1.0%), unattributed 4,900 (49.0%); 2 of 3 measured runs attributed"
        );
        assert_eq!(format_tool_class_tokens(&ToolClassBreakdown::default()), "unknown");
    }
}
