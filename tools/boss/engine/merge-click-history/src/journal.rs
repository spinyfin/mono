//! The app's Merge click journal.
//!
//! One JSON object per line. Every record carries the `click_id` the app
//! minted at the press (empty for session-level records such as
//! `recording_gap`). Writers: `MergeClickJournal.swift`.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, BufReader};
use std::path::Path;

use boss_protocol::{MergeClick, MergeClickCoverage, MergeClickCoverageGap, MergeClickEvent};
use serde::Deserialize;

use crate::days::day_files;
use crate::{Scope, Window};

pub const JOURNAL_FILE_PREFIX: &str = "merge-clicks-";

/// `merge-clicks-YYYY-MM-DD.jsonl` for the UTC day of `ts_ms`.
pub fn journal_file_name(ts_ms: i64) -> String {
    format!("{JOURNAL_FILE_PREFIX}{}.jsonl", crate::days::utc_day(ts_ms))
}

#[derive(Debug, Clone, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub(crate) struct JournalRecord {
    pub ts_epoch_ms: i64,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub click_id: String,
    pub event: String,
    #[serde(default)]
    pub seq: Option<u64>,
    #[serde(default)]
    pub app_session: Option<String>,
    #[serde(default)]
    pub work_item_id: Option<String>,
    #[serde(default)]
    pub pr_url: Option<String>,
    #[serde(default)]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub surface: Option<String>,
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    /// On `recording_gap`: when records first started failing to persist.
    #[serde(default)]
    pub gap_started_epoch_ms: Option<i64>,
}

pub(crate) const PRESS: &str = "press";
pub(crate) const BLOCKED_PRESS: &str = "blocked_press";

pub(crate) fn load(
    dir: Option<&Path>,
    window: Window,
    scope: &Scope,
    coverage: &mut MergeClickCoverage,
) -> Vec<MergeClick> {
    let Some(dir) = dir else {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("journal_unavailable")
                .detail("This engine has no diagnostics directory, so the app's click journal cannot be read.")
                .build(),
        );
        return Vec::new();
    };
    let files = match day_files(dir, JOURNAL_FILE_PREFIX) {
        Ok(files) => files,
        Err(error) => {
            coverage.gaps.push(
                MergeClickCoverageGap::builder()
                    .kind("journal_unavailable")
                    .detail(format!(
                        "Could not list the click journal in {}: {error}",
                        dir.display()
                    ))
                    .build(),
            );
            return Vec::new();
        }
    };
    if files.is_empty() {
        coverage.gaps.push(
            MergeClickCoverageGap::builder()
                .kind("journal_empty")
                .detail(format!(
                    "No click journal files in {} yet; no press has been recorded by an app with click recording.",
                    dir.display()
                ))
                .build(),
        );
    }

    // Filter by press time after joining: replies and flag transitions can
    // fall on a different day from the press or requested window.
    let mut records = Vec::new();
    for (_, path) in &files {
        coverage.journal_files_scanned += 1;
        read_records(path, &mut records, coverage);
    }

    let failures = dir.with_file_name(format!(
        "{}.merge-click-failures",
        dir.file_name().unwrap_or_default().to_string_lossy()
    ));
    if failures.exists() {
        match day_files(&failures, "merge-click-failure-") {
            Ok(files) => {
                for (_, path) in files {
                    read_records(&path, &mut records, coverage);
                }
            }
            Err(error) => coverage.gaps.push(
                MergeClickCoverageGap::builder()
                    .kind("failure_evidence_unavailable")
                    .detail(format!(
                        "Could not read independent recording failure evidence: {error}"
                    ))
                    .build(),
            ),
        }
    }
    let mut seen = HashSet::new();
    records.retain(|record| record.event_id.as_ref().is_none_or(|id| seen.insert(id.clone())));
    records.sort_by_key(|record| (record.ts_epoch_ms, record.seq.unwrap_or(0)));

    coverage.journal_starts_at_epoch_ms = records.iter().map(|record| record.ts_epoch_ms).min();
    // A successfully written checkpoint cannot attest to later unwritten
    // presses. Keep each session tail uncertain through the next session,
    // even if the old process died while its destination was unavailable.
    let mut sessions: BTreeMap<String, (i64, i64)> = BTreeMap::new();
    for record in &records {
        if let Some(session) = &record.app_session {
            let range = sessions
                .entry(session.clone())
                .or_insert((record.ts_epoch_ms, record.ts_epoch_ms));
            range.0 = range.0.min(record.ts_epoch_ms);
            range.1 = range.1.max(record.ts_epoch_ms);
        }
    }
    let mut sessions: Vec<_> = sessions.into_values().collect();
    sessions.sort();
    for (index, &(_, last)) in sessions.iter().enumerate() {
        push_gap_if_overlapping(coverage, window, MergeClickCoverageGap::builder()
            .kind("unverified_session_tail")
            .from_epoch_ms(last)
            .maybe_until_epoch_ms(sessions.get(index + 1).map(|range| range.0.max(last)))
            .detail("Recording after this session's last durable checkpoint cannot be verified; unwritten presses may have been lost on restart.")
            .build());
    }
    emit_recording_gaps(&records, window, coverage);

    let mut by_click: BTreeMap<String, Vec<JournalRecord>> = BTreeMap::new();
    let mut disabled_since: Option<i64> = None;
    for record in records {
        if record.click_id.is_empty() {
            session_record(&record, window, &mut disabled_since, coverage);
        } else {
            by_click.entry(record.click_id.clone()).or_default().push(record);
        }
    }
    if let Some(from) = disabled_since {
        push_gap_if_overlapping(
            coverage,
            window,
            MergeClickCoverageGap::builder()
                .kind("recording_disabled")
                .from_epoch_ms(from)
                .detail("Click recording was switched off with the merge_click_history flag and is still off.")
                .build(),
        );
    }

    by_click
        .into_iter()
        .map(|(click_id, events)| click_from_records(click_id, events))
        .filter(|click| {
            window.contains(click.pressed_at_epoch_ms)
                && scope.matches(click.work_item_id.as_deref(), click.pr_url.as_deref())
        })
        .collect()
}

fn read_records(path: &Path, records: &mut Vec<JournalRecord>, coverage: &mut MergeClickCoverage) {
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            coverage.gaps.push(
                MergeClickCoverageGap::builder()
                    .kind("unreadable_file")
                    .detail(format!("Could not open {}: {error}", path.display()))
                    .build(),
            );
            return;
        }
    };
    for line in BufReader::new(file).lines() {
        let Ok(line) = line else {
            coverage.unparseable_lines += 1;
            continue;
        };
        if line.trim().is_empty() {
            continue;
        }
        match serde_json::from_str::<JournalRecord>(&line) {
            Ok(record) => records.push(record),
            Err(_) => coverage.unparseable_lines += 1,
        }
    }
}

fn session_record(
    record: &JournalRecord,
    window: Window,
    disabled_since: &mut Option<i64>,
    coverage: &mut MergeClickCoverage,
) {
    match record.event.as_str() {
        "recording_disabled" => {
            disabled_since.get_or_insert(record.ts_epoch_ms);
        }
        // A restarted app begins a new recording session; an earlier off
        // interval must not remain open across a restart that records again.
        "session_started" | "recording_enabled" => {
            if let Some(from) = disabled_since.take() {
                push_gap_if_overlapping(
                    coverage,
                    window,
                    MergeClickCoverageGap::builder()
                        .kind("recording_disabled")
                        .from_epoch_ms(from)
                        .until_epoch_ms(record.ts_epoch_ms)
                        .detail("Click recording was switched off with the merge_click_history flag.")
                        .build(),
                );
            }
        }
        _ => {}
    }
}

/// Independent failure evidence carries the failing record's seq, not 0, so it
/// has no `until` of its own. A later recovery record (seq 0, same
/// `gap_started_epoch_ms`) closes that interval; an unrecovered one is bounded
/// by the next session start so it does not match every later window.
fn emit_recording_gaps(records: &[JournalRecord], window: Window, coverage: &mut MergeClickCoverage) {
    let session_starts: Vec<i64> = records
        .iter()
        .filter(|record| record.event == "session_started")
        .map(|record| record.ts_epoch_ms)
        .collect();
    let recovered: HashSet<Option<i64>> = records
        .iter()
        .filter(|record| record.event == "recording_gap" && record.seq == Some(0))
        .map(|record| record.gap_started_epoch_ms)
        .collect();
    for record in records.iter().filter(|record| record.event == "recording_gap") {
        let recovered_closed = record.seq == Some(0);
        if !recovered_closed && recovered.contains(&record.gap_started_epoch_ms) {
            continue;
        }
        let until = if recovered_closed {
            Some(record.ts_epoch_ms)
        } else {
            session_starts.iter().copied().find(|&start| start > record.ts_epoch_ms)
        };
        push_gap_if_overlapping(
            coverage,
            window,
            MergeClickCoverageGap::builder()
                .kind("recording_failed")
                .maybe_from_epoch_ms(record.gap_started_epoch_ms)
                .maybe_until_epoch_ms(until)
                .detail(
                    record
                        .detail
                        .clone()
                        .unwrap_or_else(|| "The app could not write click records.".to_owned()),
                )
                .build(),
        );
    }
}

fn push_gap_if_overlapping(coverage: &mut MergeClickCoverage, window: Window, gap: MergeClickCoverageGap) {
    let starts_before_until = window
        .until_ms
        .is_none_or(|until| gap.from_epoch_ms.is_none_or(|from| from < until));
    let ends_after_since = window
        .since_ms
        .is_none_or(|since| gap.until_epoch_ms.is_none_or(|end| end >= since));
    if starts_before_until && ends_after_since {
        coverage.gaps.push(gap);
    }
}

fn click_from_records(click_id: String, records: Vec<JournalRecord>) -> MergeClick {
    let press = records
        .iter()
        .find(|record| matches!(record.event.as_str(), PRESS | BLOCKED_PRESS | "programmatic_request"));
    let kind = press.map_or("orphan_events", |record| record.event.as_str()).to_owned();
    let pressed_at = press.or(records.first()).map_or(0, |record| record.ts_epoch_ms);
    let first = |field: fn(&JournalRecord) -> &Option<String>| {
        press
            .and_then(|record| field(record).clone())
            .or_else(|| records.iter().find_map(|record| field(record).clone()))
    };
    let work_item_id = first(|record| &record.work_item_id);
    let pr_url = first(|record| &record.pr_url);
    let head_sha = first(|record| &record.head_sha);
    let surface = first(|record| &record.surface);
    let input = first(|record| &record.input);
    let events: Vec<MergeClickEvent> = records
        .iter()
        .map(|record| {
            MergeClickEvent::builder()
                .ts_epoch_ms(record.ts_epoch_ms)
                .event(record.event.clone())
                .maybe_request_id(record.request_id.clone())
                .maybe_reason(record.reason.clone())
                .maybe_detail(record.detail.clone())
                .build()
        })
        .collect();
    let request_ids = sent_request_ids(&events, &["sent"]);
    let outcome = outcome_of(&kind, &events);
    MergeClick::builder()
        .click_id(click_id)
        .source("journal")
        .certainty(if press.is_some() { "recorded" } else { "press_missing" })
        .kind(kind)
        .pressed_at_epoch_ms(pressed_at)
        .maybe_work_item_id(work_item_id)
        .maybe_pr_url(pr_url)
        .maybe_reviewed_head_sha(head_sha)
        .maybe_surface(surface)
        .maybe_input(input)
        .outcome(outcome)
        .request_ids(request_ids)
        .events(events)
        .build()
}

/// Distinct request ids carried by `sent_events`, in first-seen order.
pub(crate) fn sent_request_ids(events: &[MergeClickEvent], sent_events: &[&str]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for event in events {
        if !sent_events.contains(&event.event.as_str()) {
            continue;
        }
        if let Some(id) = event.request_id.as_ref().filter(|id| !id.is_empty())
            && !ids.contains(id)
        {
            ids.push(id.clone());
        }
    }
    ids
}

/// What the press finally came to: the last event after the press, as
/// `event` or `event:reason`. A blocked press is `blocked:<reason>`.
pub(crate) fn outcome_of(kind: &str, events: &[MergeClickEvent]) -> String {
    let with_reason = |event: &MergeClickEvent, name: &str| match event.reason.as_deref().filter(|r| !r.is_empty()) {
        Some(reason) => format!("{name}:{reason}"),
        None => name.to_owned(),
    };
    if kind == BLOCKED_PRESS {
        return events
            .iter()
            .find(|event| event.event == BLOCKED_PRESS)
            .map_or_else(|| "blocked".to_owned(), |event| with_reason(event, "blocked"));
    }
    events
        .iter()
        .rev()
        .find(|event| event.event != PRESS && event.event != "button_clicked")
        .map_or_else(|| "pressed".to_owned(), |event| with_reason(event, &event.event))
}
