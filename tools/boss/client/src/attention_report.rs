//! Shared CLI request and generic presentation for the attention health report.
use anyhow::{Result, bail};
use boss_protocol::{AttentionReport, AttentionReportMetric, FrontendEvent, FrontendRequest};

/// Parse `--since <window>` into Unix epoch seconds. Accepts relative
/// durations (`7d`, `28d`, `90d`, `24h`), RFC3339, `YYYY-MM-DD`, or Unix epoch.
pub fn parse_since(raw: &str) -> Result<i64> {
    let now = boss_engine_utils::epoch_time::now_epoch_secs();
    crate::parse_time_spec_secs(raw, now, true, false)
}

pub async fn fetch(client: &mut crate::BossClient, since: Option<&str>) -> Result<AttentionReport> {
    let since_epoch_s = since.map(parse_since).transpose()?;
    match client
        .send_request(&FrontendRequest::GetAttentionReport { since_epoch_s })
        .await?
    {
        FrontendEvent::AttentionReport { report } => Ok(report),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => bail!("{message}"),
        event => bail!("unexpected attention-report response: {event:?}"),
    }
}

fn format_duration_secs(seconds: i64) -> String {
    let secs = seconds.max(0);
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    let rem = secs % 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d {hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h {mins}m")
        } else {
            format!("{hours}h")
        }
    } else if mins > 0 {
        if rem > 0 {
            format!("{mins}m {rem}s")
        } else {
            format!("{mins}m")
        }
    } else {
        format!("{rem}s")
    }
}

fn format_metric(metric: &AttentionReportMetric) -> String {
    match metric {
        AttentionReportMetric::Count { count } => count.to_string(),
        AttentionReportMetric::DurationSecs { seconds } => {
            seconds.map_or_else(|| "n/a".to_owned(), format_duration_secs)
        }
        AttentionReportMetric::Share {
            numerator,
            denominator,
            ratio,
        } => match ratio {
            Some(r) => format!("{:.1}% ({numerator}/{denominator})", r * 100.0),
            None => format!("n/a ({numerator}/{denominator})"),
        },
        AttentionReportMetric::Text { text } => text.clone(),
    }
}

/// Render an [`AttentionReport`] generically from its titled sections and
/// labelled values so newly added sections render without client changes.
pub fn render(report: &AttentionReport) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let generated = boss_engine_utils::iso8601::format_epoch_iso8601(report.generated_at_epoch_s);
    match report.since_epoch_s {
        Some(since) => {
            let since_iso = boss_engine_utils::iso8601::format_epoch_iso8601(since);
            writeln!(out, "Attention health (generated {generated}, since {since_iso})").unwrap();
        }
        None => {
            writeln!(out, "Attention health (generated {generated}, all-time)").unwrap();
        }
    }

    for section in &report.sections {
        writeln!(out).unwrap();
        writeln!(out, "{}", section.title).unwrap();
        if let Some(description) = section.description.as_deref()
            && !description.trim().is_empty()
        {
            writeln!(out, "  {description}").unwrap();
        }
        if section.values.is_empty() {
            writeln!(out, "  (none)").unwrap();
            continue;
        }
        let mut current_group: Option<&str> = None;
        for item in &section.values {
            let item_group = item.group.as_deref();
            if item_group != current_group {
                current_group = item_group;
                if let Some(group) = current_group {
                    writeln!(out, "  {group}:").unwrap();
                }
            }
            let indent = if current_group.is_some() { "    " } else { "  " };
            let formatted = format_metric(&item.value);
            match item.note.as_deref().filter(|n| !n.trim().is_empty()) {
                Some(note) => writeln!(out, "{indent}{}: {formatted}  [{note}]", item.label).unwrap(),
                None => writeln!(out, "{indent}{}: {formatted}", item.label).unwrap(),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{AttentionReportSection, AttentionReportValue};

    #[test]
    fn parse_since_accepts_relative_and_date_and_rejects_invalid() {
        assert!(parse_since("7d").is_ok());
        assert!(parse_since("28d").is_ok());
        assert!(parse_since("2026-12-01").is_ok());
        assert!(parse_since("not-a-window").is_err());
    }

    #[test]
    fn render_prints_sections_groups_metrics_and_notes_generically() {
        let report = AttentionReport {
            generated_at_epoch_s: 1_800_000_000,
            since_epoch_s: Some(1_799_395_200),
            sections: vec![
                AttentionReportSection {
                    id: "card_questions".into(),
                    title: "Card questions".into(),
                    description: Some("Windowed outcomes and open backlog.".into()),
                    values: vec![
                        AttentionReportValue::count("opened", "Opened", 10),
                        AttentionReportValue::duration_secs("median", "Median time to answer", Some(5400)),
                        AttentionReportValue::duration_secs("none_dur", "No sample", None),
                        AttentionReportValue::count("by_producer.worker.opened", "Opened", 6)
                            .with_group("Producer: Worker"),
                    ],
                },
                AttentionReportSection {
                    id: "attention_groups".into(),
                    title: "Attention groups".into(),
                    description: None,
                    values: vec![
                        AttentionReportValue::share("acted_on_share", "Acted-on share", 1, 4)
                            .with_group("Closed outcomes"),
                        AttentionReportValue::share("empty_share", "Empty share", 0, 0).with_group("Closed outcomes"),
                    ],
                },
                AttentionReportSection {
                    id: "engine_signals".into(),
                    title: "Engine signals".into(),
                    description: None,
                    values: vec![
                        AttentionReportValue::text("stale_kinds", "Stale kinds", "kind_a, kind_b")
                            .with_note("Open > 7d, 0 resolved in 30d"),
                    ],
                },
            ],
        };

        let rendered = render(&report);
        assert!(rendered.contains("Attention health (generated "));
        assert!(rendered.contains("since "));
        assert!(rendered.contains("Card questions\n"));
        assert!(rendered.contains("  Opened: 10\n"));
        assert!(rendered.contains("  Median time to answer: 1h 30m\n"));
        assert!(rendered.contains("  No sample: n/a\n"));
        assert!(rendered.contains("  Producer: Worker:\n    Opened: 6\n"));
        assert!(rendered.contains("  Closed outcomes:\n    Acted-on share: 25.0% (1/4)\n"));
        assert!(rendered.contains("    Empty share: n/a (0/0)\n"));
        assert!(rendered.contains("  Stale kinds: kind_a, kind_b  [Open > 7d, 0 resolved in 30d]\n"));
    }

    #[test]
    fn format_duration_secs_handles_units_cleanly() {
        assert_eq!(format_duration_secs(0), "0s");
        assert_eq!(format_duration_secs(45), "45s");
        assert_eq!(format_duration_secs(120), "2m");
        assert_eq!(format_duration_secs(125), "2m 5s");
        assert_eq!(format_duration_secs(7200), "2h");
        assert_eq!(format_duration_secs(7260), "2h 1m");
        assert_eq!(format_duration_secs(86400), "1d");
        assert_eq!(format_duration_secs(90000), "1d 1h");
    }
}
