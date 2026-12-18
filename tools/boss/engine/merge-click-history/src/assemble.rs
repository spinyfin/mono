//! Join loaded clicks with engine receipts into the report.

use std::collections::{BTreeSet, HashMap};

use boss_protocol::{
    MergeClickCoverageGap, MergeClickHistoryFilter, MergeClickHistoryReport, MergeClickTotals, MergeEngineRequest,
};

use crate::journal::{BLOCKED_PRESS, PRESS};
use crate::{LoadedClicks, Scope, Window};

pub const DEFAULT_LIMIT: u32 = 200;
pub const MAX_LIMIT: u32 = 2000;

/// Build the report. `engine_requests` are every `requested` receipt for the
/// work items in scope (or, for an unscoped read, for the items the clicks
/// name); receipts outside the window are dropped here.
pub fn assemble(
    filter: MergeClickHistoryFilter,
    scope: &Scope,
    loaded: LoadedClicks,
    mut engine_requests: Vec<MergeEngineRequest>,
) -> MergeClickHistoryReport {
    let window = Window {
        since_ms: filter.since_epoch_ms,
        until_ms: filter.until_epoch_ms,
    };
    let LoadedClicks {
        mut clicks,
        mut coverage,
    } = loaded;
    engine_requests.retain(|request| window.contains(request.received_at_epoch_ms));
    engine_requests.sort_by_key(|request| request.received_at_epoch_ms);

    let click_by_request: HashMap<String, String> = clicks
        .iter()
        .flat_map(|click| click.request_ids.iter().map(|id| (id.clone(), click.click_id.clone())))
        .collect();
    let mut receipts_by_click: HashMap<String, Vec<String>> = HashMap::new();
    for request in &mut engine_requests {
        let Some(id) = &request.request_id else { continue };
        if let Some(click_id) = click_by_request.get(id) {
            request.click_id = Some(click_id.clone());
            receipts_by_click.entry(click_id.clone()).or_default().push(id.clone());
        }
    }
    for click in &mut clicks {
        click.engine_receipts = receipts_by_click.remove(&click.click_id).unwrap_or_default();
    }

    let journal = |kind: &str| {
        clicks
            .iter()
            .filter(|click| click.source == "journal" && click.kind == kind)
            .count() as u64
    };
    let requests_sent: BTreeSet<&String> = clicks.iter().flat_map(|click| &click.request_ids).collect();
    let totals = MergeClickTotals {
        clicks: journal(PRESS),
        blocked_presses: journal(BLOCKED_PRESS),
        legacy_clicks: clicks
            .iter()
            .filter(|click| click.source != "journal" && click.kind == PRESS)
            .count() as u64,
        requests_sent: requests_sent.len() as u64,
        engine_requests: engine_requests.len() as u64,
        engine_requests_linked: engine_requests
            .iter()
            .filter(|request| request.click_id.is_some())
            .count() as u64,
    };

    if coverage
        .journal_starts_at_epoch_ms
        .is_some_and(|start| filter.since_epoch_ms.is_none_or(|since| since < start))
    {
        coverage.gaps.insert(
            0,
            MergeClickCoverageGap::builder()
                .kind("before_journal")
                .maybe_from_epoch_ms(filter.since_epoch_ms)
                .maybe_until_epoch_ms(coverage.journal_starts_at_epoch_ms)
                .detail(
                    "The click journal starts here. Earlier presses are known only from legacy merge diagnostics, \
                     when those survive, and otherwise only from engine requests, which cannot count clicks.",
                )
                .build(),
        );
    }
    let missing = clicks.iter().filter(|click| click.certainty == "press_missing").count();
    if missing > 0 {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("missing_press")
                .detail(format!(
                    "{missing} event group(s) have no surviving press record and are excluded from click totals."
                ))
                .build(),
        );
    }
    let unlinked = totals.engine_requests - totals.engine_requests_linked;
    if unlinked > 0 {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("unlinked_engine_requests")
                .detail(format!(
                    "{unlinked} engine merge request(s) match no recorded click: sent by the CLI or a socket \
                     client, by an app without click recording, or while recording was unavailable."
                ))
                .build(),
        );
    }
    if scope.is_unscoped() {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("unscoped_engine_requests")
                .detail(
                    "Unscoped read: engine requests are listed only for work items that have a recorded click. \
                     Narrow by item or PR to see every engine request for it.",
                )
                .build(),
        );
    }

    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
    let matching_clicks = clicks.len() as u64;
    let mut truncated = false;
    if clicks.len() > limit {
        clicks.drain(..clicks.len() - limit);
        truncated = true;
    }
    if engine_requests.len() > MAX_LIMIT as usize {
        engine_requests.drain(..engine_requests.len() - MAX_LIMIT as usize);
        truncated = true;
    }

    MergeClickHistoryReport {
        filter,
        work_item_ids: scope.work_item_ids.iter().cloned().collect(),
        prs: scope.prs.iter().cloned().collect(),
        clicks,
        engine_requests,
        totals,
        coverage,
        matching_clicks,
        truncated,
    }
}
