//! Merge clicks reconstructed from the app's older merge diagnostics.
//!
//! Before the click journal, the app wrote `merge_<event>` records into its
//! IPC transcript (`ipc/ipc-YYYY-MM-DD.jsonl`, kept seven days). Those records
//! may lack a click id, so older presses are inferred: each `merge_button_clicked`
//! opens a new click for its work item and later merge records for the same
//! item (or the same request id) attach to it. Only `merge_*` lines are read,
//! and only the named merge fields are copied out of them; every other IPC
//! record is skipped without being parsed.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::Path;

use boss_protocol::{MergeClick, MergeClickCoverage, MergeClickCoverageGap, MergeClickEvent};
use serde::Deserialize;
use serde_json::Value;

use crate::days::day_files;
use crate::journal::{outcome_of, sent_request_ids};
use crate::{Scope, Window};

pub const LEGACY_IPC_FILE_PREFIX: &str = "ipc-";

/// The `kind` prefix the app's merge diagnostics use. Lines without it are
/// unrelated IPC traffic and are never parsed.
const MERGE_KIND_MARKER: &str = "\"kind\":\"merge_";

#[derive(Debug, Deserialize)]
struct LegacyLine {
    ts_epoch_ms: i64,
    #[serde(default)]
    request_id: Option<String>,
    kind: String,
    #[serde(default)]
    body: Option<Value>,
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct LegacyEvent {
    click_id: Option<String>,
    pr_url: Option<String>,
    ts_epoch_ms: i64,
    event: String,
    request_id: Option<String>,
    work_item_id: Option<String>,
    surface: Option<String>,
    reason: Option<String>,
    detail: Option<String>,
}

pub(crate) fn load(
    dir: Option<&Path>,
    window: Window,
    scope: &Scope,
    coverage: &mut MergeClickCoverage,
) -> Vec<MergeClick> {
    let Some(dir) = dir else { return Vec::new() };
    let files = match day_files(dir, LEGACY_IPC_FILE_PREFIX) {
        Ok(files) => files,
        Err(error) => {
            coverage.gaps.push(
                MergeClickCoverageGap::builder()
                    .kind("legacy_unavailable")
                    .detail(format!(
                        "Could not list the app's IPC log in {}: {error}",
                        dir.display()
                    ))
                    .build(),
            );
            return Vec::new();
        }
    };
    let mut events = Vec::new();
    for (_, path) in &files {
        coverage.legacy_files_scanned += 1;
        read_events(path, &mut events, coverage);
    }
    events.sort_by_key(|event| event.ts_epoch_ms);

    let clicks: Vec<MergeClick> = group(events)
        .into_iter()
        .filter(|click| {
            window.contains(click.pressed_at_epoch_ms)
                && scope.matches(click.work_item_id.as_deref(), click.pr_url.as_deref())
        })
        .collect();
    if !clicks.is_empty() {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("legacy_inferred")
                .detail(
                    "Clicks marked legacy_ipc were reconstructed from the app's older merge diagnostics. Those \
                     older records have no click id, so grouping events into one press can be inferred; presses on \
                     disabled controls, keyboard or accessibility input, and presses that never reached the \
                     merge handler were not recorded; the IPC log keeps only seven days.",
                )
                .build(),
        );
    }
    clicks
}

fn read_events(path: &Path, events: &mut Vec<LegacyEvent>, coverage: &mut MergeClickCoverage) {
    let Ok(file) = std::fs::File::open(path) else {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("unreadable_file")
                .detail(format!("Could not open {}", path.display()))
                .build(),
        );
        return;
    };
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else { continue };
        if !line.contains(MERGE_KIND_MARKER) {
            continue;
        }
        let Ok(parsed) = serde_json::from_str::<LegacyLine>(&line) else {
            coverage.unparseable_lines += 1;
            continue;
        };
        let Some(event) = parsed.kind.strip_prefix("merge_") else {
            continue;
        };
        let body = parsed.body.unwrap_or(Value::Null);
        let field = |name: &str| {
            body.get(name)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let (reason, detail) = match event {
            "click_dropped" => (field("reason"), None),
            "confirmation_answer" => (field("answer"), field("dialog")),
            "request_started" => (None, field("origin")),
            "reply" => (field("type"), field("message").or_else(|| field("action"))),
            _ => (None, None),
        };
        events.push(
            LegacyEvent::builder()
                .maybe_click_id(field("click_id"))
                .maybe_pr_url(field("pr_url"))
                .ts_epoch_ms(parsed.ts_epoch_ms)
                .event(event)
                .maybe_request_id(parsed.request_id.filter(|id| !id.is_empty()))
                .maybe_work_item_id(field("work_item_id"))
                .maybe_surface(field("surface"))
                .maybe_reason(reason)
                .maybe_detail(detail)
                .build(),
        );
    }
}

fn group(events: Vec<LegacyEvent>) -> Vec<MergeClick> {
    let mut drafts: Vec<MergeClick> = Vec::new();
    let mut open_by_item: HashMap<String, usize> = HashMap::new();
    let mut by_request: HashMap<String, usize> = HashMap::new();
    for event in events {
        let index = if event.event == "button_clicked" {
            let Some(item) = event.work_item_id.clone() else {
                continue;
            };
            drafts.push(
                MergeClick::builder()
                    .click_id(
                        event
                            .click_id
                            .clone()
                            .unwrap_or_else(|| format!("legacy:{}:{item}:{}", event.ts_epoch_ms, drafts.len())),
                    )
                    .source("legacy_ipc")
                    .certainty("inferred")
                    .kind("press")
                    .pressed_at_epoch_ms(event.ts_epoch_ms)
                    .work_item_id(item.clone())
                    .maybe_surface(event.surface.clone())
                    .outcome("pressed")
                    .build(),
            );
            open_by_item.insert(item, drafts.len() - 1);
            drafts.len() - 1
        } else {
            let by_id = event.request_id.as_ref().and_then(|id| by_request.get(id)).copied();
            let by_item = event
                .work_item_id
                .as_ref()
                .and_then(|item| open_by_item.get(item))
                .copied();
            if let Some(index) = by_id.or(by_item) {
                index
            } else {
                let Some(item) = event.work_item_id.clone() else {
                    continue;
                };
                drafts.push(
                    MergeClick::builder()
                        .click_id(
                            event
                                .click_id
                                .clone()
                                .unwrap_or_else(|| format!("legacy:{}:{item}:{}", event.ts_epoch_ms, drafts.len())),
                        )
                        .source("legacy_ipc")
                        .certainty("press_missing")
                        .kind("orphan_events")
                        .pressed_at_epoch_ms(event.ts_epoch_ms)
                        .work_item_id(item.clone())
                        .outcome("unknown")
                        .build(),
                );
                open_by_item.insert(item, drafts.len() - 1);
                drafts.len() - 1
            }
        };
        if let Some(id) = &event.request_id {
            by_request.entry(id.clone()).or_insert(index);
        }
        let click = &mut drafts[index];
        if click.pr_url.is_none() {
            click.pr_url = event.pr_url.clone();
        }
        if click.surface.is_none() {
            click.surface = event.surface.clone();
        }
        click.events.push(
            MergeClickEvent::builder()
                .ts_epoch_ms(event.ts_epoch_ms)
                .event(event.event)
                .maybe_request_id(event.request_id)
                .maybe_reason(event.reason)
                .maybe_detail(event.detail)
                .build(),
        );
    }
    drafts
        .into_iter()
        .map(|mut click| {
            click.request_ids = sent_request_ids(&click.events, &["request_scheduled", "request_sent"]);
            click.outcome = outcome_of("press", &click.events);
            click
        })
        .collect()
}
