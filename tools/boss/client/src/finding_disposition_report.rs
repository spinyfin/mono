//! Shared CLI request and presentation for recorded review-finding dispositions.
use anyhow::{Result, bail};
use boss_protocol::{
    FindingDispositionFilter, FindingDispositionReport, FindingDispositionRow, FindingRejectionGroup, FrontendEvent,
    FrontendRequest,
};

pub async fn fetch(
    client: &mut crate::BossClient,
    filter: FindingDispositionFilter,
) -> Result<FindingDispositionReport> {
    match client
        .send_request(&FrontendRequest::GetFindingDispositionReport { filter })
        .await?
    {
        FrontendEvent::FindingDispositionReport { report } => Ok(report),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => bail!("{message}"),
        event => bail!("unexpected finding-disposition response: {event:?}"),
    }
}

fn percent(rate: Option<f64>) -> String {
    rate.map_or_else(|| "n/a".to_owned(), |rate| format!("{:.0}%", rate * 100.0))
}

fn render_groups(out: &mut String, title: &str, groups: &[FindingRejectionGroup]) {
    use std::fmt::Write;
    writeln!(out, "{title}:").unwrap();
    if groups.is_empty() {
        writeln!(out, "  (none)").unwrap();
    }
    for group in groups {
        match group.findings {
            Some(findings) => writeln!(
                out,
                "  {}  rejected {} of {} findings ({})",
                group.key,
                group.rejected,
                findings,
                percent(group.rejection_rate)
            ),
            None => writeln!(out, "  {}  rejected {}", group.key, group.rejected),
        }
        .unwrap();
    }
}

/// How the repo owner has ruled on a rejection, for a one-line listing.
fn confirmation_label(row: &FindingDispositionRow) -> String {
    match (row.owner_answer.as_deref(), row.triggered_confirmation) {
        (Some(answer), _) => format!("owner {answer}"),
        (None, true) => "awaiting owner decision".to_owned(),
        (None, false) => "recorded".to_owned(),
    }
}

/// The rejected findings and their evidence, one block each.
pub fn render_rows(rows: &[FindingDispositionRow]) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for row in rows {
        let created = row.created_at.parse::<i64>().map_or_else(
            |_| row.created_at.clone(),
            boss_engine_utils::iso8601::format_epoch_iso8601,
        );
        let item = row
            .work_item_short_id
            .map_or_else(|| row.work_item_id.clone(), |short| format!("#{short}"));
        writeln!(
            out,
            "  {created}  {item}  `{}` [{}] {} ({})  sources: {}",
            row.finding_id,
            row.severity,
            row.disposition,
            confirmation_label(row),
            if row.reviewer_sources.is_empty() {
                "unknown".to_owned()
            } else {
                row.reviewer_sources.join(", ")
            },
        )
        .unwrap();
        writeln!(out, "      evidence: {}", row.evidence.trim().replace('\n', " ")).unwrap();
    }
    out
}

pub fn render(report: &FindingDispositionReport) -> String {
    use std::fmt::Write;
    let stats = &report.stats;
    let mut out = String::new();
    writeln!(
        out,
        "Findings sent to revision workers: {}  rejected: {} ({})",
        stats.findings_total,
        stats.rejected_total,
        percent(stats.rejection_rate)
    )
    .unwrap();
    render_groups(&mut out, "By product", &stats.by_product);
    render_groups(&mut out, "By severity", &stats.by_severity);
    render_groups(&mut out, "By disposition", &stats.by_disposition);
    render_groups(&mut out, "By reviewer source", &stats.by_source);
    let confirmations = &stats.confirmations;
    writeln!(
        out,
        "Owner decisions: raised {}  confirmed {}  overturned {}  pending {}  overturn rate {}",
        confirmations.raised,
        confirmations.confirmed,
        confirmations.overturned,
        confirmations.pending,
        percent(confirmations.overturn_rate)
    )
    .unwrap();
    if !report.rows.is_empty() {
        writeln!(out, "Rejections:").unwrap();
        out.push_str(&render_rows(&report.rows));
    }
    out
}
