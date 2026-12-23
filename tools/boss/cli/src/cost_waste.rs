//! `boss cost waste`: a window's token waste by category, as the engine
//! computed it for the stage breakdown.

use boss_protocol::{TokenUsageStageBreakdownReport, UsageWasteBreakdown, short_id_label};

use super::driver_coverage::{mark_minimum_usd, unpriced_lines};
use super::{
    DisplayTz, format_epoch, format_measurement_tokens, format_usd_estimate, new_dynamic_table, print_table,
    resolve_window,
};
use crate::*;

#[derive(Debug, Clone, Args)]
pub(crate) struct CostWasteArgs {
    /// Start of the window: an RFC3339 timestamp (e.g.
    /// `2026-07-01T00:00:00Z`) or a relative duration ago (`24h`, `7d`,
    /// `2w`).
    #[arg(long)]
    pub(crate) since: String,

    /// End of the window, same accepted formats as `--since`. Defaults
    /// to now.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Include an estimated USD figure alongside the token totals. Always
    /// labelled as an estimate.
    #[arg(long)]
    pub(crate) usd: bool,

    /// Print report timestamps in UTC instead of this host's local time.
    #[arg(long)]
    pub(crate) utc: bool,
}

fn percent(share: Option<f64>) -> String {
    share.map_or_else(|| "—".to_owned(), |share| format!("{:.1}%", share * 100.0))
}

fn usd(measurement: &boss_protocol::CostMeasurement) -> String {
    measurement.estimated_usd.map_or_else(
        || "—".to_owned(),
        |value| mark_minimum_usd(format_usd_estimate(value), measurement),
    )
}

/// The category table, including the all-waste row.
fn category_rows(waste: &UsageWasteBreakdown) -> Vec<Vec<String>> {
    let row = |label: &str, measurement: &boss_protocol::CostMeasurement, share: Option<f64>| {
        vec![
            label.to_owned(),
            format_measurement_tokens(measurement),
            percent(share),
            measurement.runs_total.to_string(),
            usd(measurement),
        ]
    };
    waste
        .categories
        .iter()
        .map(|category| {
            let label = if category.soft {
                format!("{} (soft)", category.label)
            } else {
                category.label.clone()
            };
            row(&label, &category.measurement, category.share_of_total_tokens)
        })
        .chain([row("All waste", &waste.total, waste.share_of_total_tokens)])
        .collect()
}

/// What each non-empty category is made of.
fn detail_lines(waste: &UsageWasteBreakdown) -> Vec<String> {
    let mut lines = Vec::new();
    for category in waste.categories.iter().filter(|c| c.measurement.runs_total > 0) {
        lines.push(String::new());
        lines.push(format!("{}: {}", category.label, category.note));
        for reason in &category.end_reasons {
            lines.push(format!(
                "  end reason {}: {} tokens, {} run(s)",
                reason.label,
                format_measurement_tokens(&reason.measurement),
                reason.measurement.runs_total,
            ));
        }
        for item in &category.items {
            let card = match short_id_label(item.short_id) {
                Some(short_id) => format!("{short_id} {}", item.name),
                None => item.name.clone(),
            };
            let deleted = if item.deleted { " (deleted)" } else { "" };
            lines.push(format!(
                "  {card}{deleted}: {} tokens, {} run(s)",
                format_measurement_tokens(&item.measurement),
                item.measurement.runs_total,
            ));
        }
        let hidden = (category.items_total as usize).saturating_sub(category.items.len());
        if hidden > 0 {
            lines.push(format!("  … and {hidden} more"));
        }
    }
    lines
}

/// What the figures leave out. Unmeasured and credit-billed runs are always
/// stated, including when there are none.
fn coverage_lines(report: &TokenUsageStageBreakdownReport, waste: &UsageWasteBreakdown) -> Vec<String> {
    let coverage = &report.coverage;
    let mut lines = vec![format!(
        "Coverage: {} run(s) in the window; {} unmeasured (no token data) and {} credit-billed (for example Kiro) \
         are left out of tokens, shares and USD, though counted under Runs",
        coverage.runs_total, coverage.runs_unmeasured, coverage.runs_excluded_credit_billed,
    )];
    lines.extend(
        coverage
            .notes
            .iter()
            .chain(&waste.notes)
            .map(|note| format!("  {}", note.detail)),
    );
    if !report.pricing_gaps.is_empty() {
        lines.push(format!(
            "  USD estimate excludes these models: {}",
            report.pricing_gaps.join(", ")
        ));
    }
    lines.extend(unpriced_lines(&coverage.by_driver));
    lines
}

fn print_waste(report: &TokenUsageStageBreakdownReport, waste: &UsageWasteBreakdown, tz: &DisplayTz) {
    println!(
        "Token waste, {} to {} ({} of {} tokens)",
        format_epoch(report.since_epoch_s, tz),
        format_epoch(report.until_epoch_s, tz),
        percent(waste.share_of_total_tokens),
        format_measurement_tokens(&report.overall),
    );
    let mut table = new_dynamic_table(["Category", "Tokens", "% of total", "Runs", "USD (estimate)"]);
    for row in category_rows(waste) {
        table.add_row(row);
    }
    print_table(table);
    for line in detail_lines(waste) {
        println!("{line}");
    }
    println!();
    for line in coverage_lines(report, waste) {
        println!("{line}");
    }
}

pub(super) async fn run_cost_waste_command(
    client: &mut BossClient,
    args: CostWasteArgs,
    ctx: &RunContext,
) -> Result<(), CliError> {
    let (since_epoch_s, until_epoch_s) = resolve_window(&args.since, args.until.as_deref())?;
    let response = client
        .send_request(&FrontendRequest::GetTokenUsageStageBreakdown(
            boss_protocol::TokenUsageStageBreakdownRequest {
                since_epoch_s,
                until_epoch_s,
                estimate_usd: args.usd,
            },
        ))
        .await
        .map_err(CliError::internal)?;
    let report = match response {
        FrontendEvent::TokenUsageStageBreakdown { report } => report,
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => {
            return Err(CliError::application(message));
        }
        other => return Err(unexpected_event("cost waste", &other)),
    };
    let Some(waste) = report.waste.as_ref() else {
        return Err(CliError::application(
            "the engine did not send a waste breakdown; restart it on a current build",
        ));
    };
    let tz = resolve_display_tz(args.utc);
    print_entity(ctx, &serde_json::json!({ "report": report }), || {
        print_waste(&report, waste, &tz)
    })
}
