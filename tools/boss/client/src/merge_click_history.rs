//! Shared request and presentation for the Merge click history
//! (`boss report merge-clicks`, `bossctl merge-clicks`).
use std::fmt::Write;

use anyhow::{Result, bail};
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_protocol::{FrontendEvent, FrontendRequest, MergeClick, MergeClickHistoryFilter, MergeClickHistoryReport};

/// Command-line scope and window for a history read.
#[derive(Debug, Clone, Copy, Default)]
pub struct HistoryArgs<'a> {
    pub item: Option<&'a str>,
    pub pr: Option<&'a str>,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub limit: Option<u32>,
}

/// Parse the window (`--since` / `--until`: relative like `2d`, a date, or an
/// RFC 3339 time) into the request filter.
pub fn filter(args: HistoryArgs<'_>, now_secs: i64) -> Result<MergeClickHistoryFilter> {
    let bound = |value: &str, end_of_day: bool| -> Result<i64> {
        Ok(crate::time_spec::parse_time_spec_secs(value, now_secs, true, end_of_day)?.saturating_mul(1000))
    };
    let since = args.since.map(|value| bound(value, false)).transpose()?;
    let until = args.until.map(|value| bound(value, true)).transpose()?;
    if let (Some(since), Some(until)) = (since, until)
        && since >= until
    {
        bail!("--since must be earlier than --until");
    }
    Ok(MergeClickHistoryFilter::builder()
        .maybe_work_item_id(args.item)
        .maybe_pr(args.pr)
        .maybe_since_epoch_ms(since)
        .maybe_until_epoch_ms(until)
        .maybe_limit(args.limit)
        .build())
}

pub async fn fetch(client: &mut crate::BossClient, filter: MergeClickHistoryFilter) -> Result<MergeClickHistoryReport> {
    match client
        .send_request(&FrontendRequest::GetMergeClickHistory { filter })
        .await?
    {
        FrontendEvent::MergeClickHistory { report } => Ok(report),
        FrontendEvent::WorkError { message } | FrontendEvent::Error { message, .. } => bail!("{message}"),
        event => bail!("unexpected merge click history response: {event:?}"),
    }
}

fn at(ms: i64) -> String {
    format_epoch_iso8601(ms.div_euclid(1000))
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

fn render_click(out: &mut String, click: &MergeClick) {
    let kind = match click.kind.as_str() {
        "blocked_press" => "blocked press",
        "programmatic_request" => "programmatic request",
        "orphan_events" => "events with no recorded press",
        _ => "press",
    };
    let legacy = if click.source == "journal" {
        ""
    } else {
        "  [legacy, inferred]"
    };
    writeln!(
        out,
        "{}  {kind}  {}  {}  via {}/{}  click {}{legacy}",
        at(click.pressed_at_epoch_ms),
        click.work_item_id.as_deref().unwrap_or("(no item)"),
        click.pr_url.as_deref().unwrap_or(""),
        click.surface.as_deref().unwrap_or("?"),
        click.input.as_deref().unwrap_or("?"),
        short(&click.click_id),
    )
    .unwrap();
    let requests = if click.request_ids.is_empty() {
        "no request sent".to_owned()
    } else {
        let listed: Vec<String> = click
            .request_ids
            .iter()
            .map(|id| {
                let receipt = if click.engine_receipts.contains(id) {
                    "engine received"
                } else {
                    "no engine receipt"
                };
                format!("{id} ({receipt})")
            })
            .collect();
        format!("requests: {}", listed.join(", "))
    };
    writeln!(out, "    outcome: {}; {requests}", click.outcome).unwrap();
    if let Some(head) = &click.reviewed_head_sha {
        writeln!(out, "    reviewed head: {}", short(head)).unwrap();
    }
    for event in &click.events {
        let mut line = format!(
            "      +{:.3}s {}",
            (event.ts_epoch_ms - click.pressed_at_epoch_ms) as f64 / 1000.0,
            event.event
        );
        if let Some(reason) = &event.reason {
            write!(line, " ({reason})").unwrap();
        }
        if let Some(request) = &event.request_id {
            write!(line, " request={request}").unwrap();
        }
        if let Some(detail) = &event.detail {
            write!(line, " — {detail}").unwrap();
        }
        writeln!(out, "{line}").unwrap();
    }
}

/// Readable report: totals first (clicks and engine requests counted apart),
/// then each click with its events, the engine requests, and coverage.
pub fn render(report: &MergeClickHistoryReport) -> String {
    let mut out = String::new();
    let mut scope: Vec<String> = report.work_item_ids.clone();
    scope.extend(report.prs.iter().cloned());
    let scope = if scope.is_empty() {
        "all work items".to_owned()
    } else {
        scope.join(", ")
    };
    let window = match (report.filter.since_epoch_ms, report.filter.until_epoch_ms) {
        (None, None) => "all recorded time".to_owned(),
        (since, until) => format!(
            "{} → {}",
            since.map_or_else(|| "start".to_owned(), at),
            until.map_or_else(|| "now".to_owned(), at)
        ),
    };
    writeln!(out, "Merge clicks for {scope} ({window})").unwrap();
    let totals = &report.totals;
    writeln!(
        out,
        "Clicks: {} recorded presses, {} presses on disabled controls, {} legacy presses (inferred)",
        totals.clicks, totals.blocked_presses, totals.legacy_clicks
    )
    .unwrap();
    writeln!(
        out,
        "Requests: {} sent by those clicks; engine received {} merge request(s), {} linked to a click",
        totals.requests_sent, totals.engine_requests, totals.engine_requests_linked
    )
    .unwrap();
    if report.truncated {
        writeln!(
            out,
            "Truncated: showing the newest {} of {} matching clicks (raise --limit).",
            report.clicks.len(),
            report.matching_clicks
        )
        .unwrap();
    }
    writeln!(out).unwrap();
    if report.clicks.is_empty() {
        writeln!(out, "No clicks recorded in this scope and window.").unwrap();
    }
    for click in &report.clicks {
        render_click(&mut out, click);
    }
    if !report.engine_requests.is_empty() {
        writeln!(out, "\nEngine merge requests:").unwrap();
        for request in &report.engine_requests {
            writeln!(
                out,
                "  {}  {}  {}  request {}  head {}  {}",
                at(request.received_at_epoch_ms),
                request.work_item_id,
                request.surface,
                request.request_id.as_deref().unwrap_or("?"),
                request.head_sha.as_deref().map_or("?", short),
                request.click_id.as_deref().map_or_else(
                    || "no matching click".to_owned(),
                    |click| format!("click {}", short(click))
                ),
            )
            .unwrap();
        }
    }
    let coverage = &report.coverage;
    writeln!(out, "\nCoverage:").unwrap();
    writeln!(
        out,
        "  journal starts {}; {} journal file(s), {} legacy IPC file(s) scanned; {} unreadable line(s) skipped",
        coverage
            .journal_starts_at_epoch_ms
            .map_or_else(|| "(no journal)".to_owned(), at),
        coverage.journal_files_scanned,
        coverage.legacy_files_scanned,
        coverage.unparseable_lines
    )
    .unwrap();
    for gap in &coverage.gaps {
        let span = match (gap.from_epoch_ms, gap.until_epoch_ms) {
            (None, None) => String::new(),
            (from, until) => format!(
                " [{} → {}]",
                from.map_or_else(|| "…".to_owned(), at),
                until.map_or_else(|| "…".to_owned(), at)
            ),
        };
        writeln!(out, "  - {}{span}: {}", gap.kind, gap.detail).unwrap();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{MergeClickCoverageGap, MergeClickEvent, MergeClickTotals};

    #[test]
    fn filter_rejects_an_inverted_window_and_converts_to_ms() {
        let now = 1_797_514_294;
        let parsed = filter(
            HistoryArgs {
                item: Some("task_a"),
                since: Some("2026-12-17"),
                until: Some("2026-12-17"),
                ..HistoryArgs::default()
            },
            now,
        )
        .unwrap();
        assert_eq!(parsed.since_epoch_ms, Some(1_797_465_600_000));
        assert_eq!(parsed.until_epoch_ms, Some(1_797_552_000_000));
        let inverted = HistoryArgs {
            since: Some("2026-12-18"),
            until: Some("2026-12-17"),
            ..HistoryArgs::default()
        };
        assert!(filter(inverted, now).is_err());
    }

    #[test]
    fn render_counts_clicks_apart_from_engine_requests_and_flags_gaps() {
        let click = MergeClick::builder()
            .click_id("0123456789abcdef")
            .source("journal")
            .certainty("recorded")
            .kind("press")
            .pressed_at_epoch_ms(1_797_514_294_000)
            .work_item_id("task_a")
            .surface("board_card")
            .input("pointer")
            .outcome("reply:accepted")
            .request_ids(vec!["r1".to_owned()])
            .engine_receipts(vec!["r1".to_owned()])
            .events(vec![
                MergeClickEvent::builder()
                    .ts_epoch_ms(1_797_514_294_250)
                    .event("sent")
                    .request_id("r1")
                    .build(),
            ])
            .build();
        let mut report = MergeClickHistoryReport {
            clicks: vec![click],
            matching_clicks: 4,
            truncated: true,
            totals: MergeClickTotals {
                clicks: 4,
                blocked_presses: 1,
                requests_sent: 1,
                engine_requests: 2,
                engine_requests_linked: 1,
                ..MergeClickTotals::default()
            },
            ..MergeClickHistoryReport::default()
        };
        report.coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("recording_failed")
                .until_epoch_ms(1_797_514_300_000)
                .detail("disk full")
                .build(),
        );
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(json["coverage"]["gaps"][0]["kind"], "recording_failed");
        assert_eq!(json["coverage"]["gaps"][0]["detail"], "disk full");
        let text = render(&report);
        assert!(
            text.contains("Clicks: 4 recorded presses, 1 presses on disabled controls"),
            "{text}"
        );
        assert!(text.contains("engine received 2 merge request(s), 1 linked"), "{text}");
        assert!(text.contains("Truncated: showing the newest 1 of 4"), "{text}");
        assert!(text.contains("r1 (engine received)"), "{text}");
        assert!(text.contains("+0.250s sent request=r1"), "{text}");
        assert!(
            text.contains("- recording_failed [… → 2026-12-17T13:31:40Z]: disk full"),
            "{text}"
        );
    }
}
