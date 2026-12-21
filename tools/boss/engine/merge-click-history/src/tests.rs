use std::path::Path;

use boss_protocol::{MergeClickHistoryFilter, TaskFieldAuditRow};
use serde_json::{Value, json};

use crate::days::utc_day;
use crate::{Scope, Sources, Window, assemble, engine_requests_from_audit, journal_file_name, load, pr_label};

const DAY_MS: i64 = 86_400_000;
/// 2026-12-17T13:31:34Z.
const T0: i64 = 1_797_514_294_000;
const PR: &str = "https://github.com/spinyfin/mono/pull/5153";

fn write_lines(dir: &Path, name: &str, lines: &[Value]) {
    use std::io::Write;
    std::fs::create_dir_all(dir).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(name))
        .unwrap();
    for line in lines {
        writeln!(file, "{line}").unwrap();
    }
}

fn record(ts: i64, click: &str, event: &str, extra: Value) -> Value {
    let mut base = json!({
        "schema": 1,
        "ts_epoch_ms": ts,
        "event_id": format!("{click}-{event}-{ts}"),
        "click_id": click,
        "event": event,
        "app_session": "session-a",
        "work_item_id": "task_a",
        "pr_url": PR,
    });
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

fn journal(dir: &Path, lines: &[Value]) {
    let ts = lines[0]["ts_epoch_ms"].as_i64().unwrap();
    write_lines(dir, &journal_file_name(ts), lines);
}

fn item_scope() -> Scope {
    Scope {
        requested_work_item_ids: ["task_a".to_owned()].into(),
        work_item_ids: ["task_a".to_owned()].into(),
        prs: [pr_label(PR).unwrap()].into(),
        pr_exclusive: false,
    }
}

fn receipt(secs: i64, request: &str) -> TaskFieldAuditRow {
    TaskFieldAuditRow::builder()
        .property("merge_intent")
        .new_value(
            json!({"event": "requested", "pr_url": PR, "head_sha": "abc123", "surface": "app_button"}).to_string(),
        )
        .actor("human")
        .basis(format!(
            "handle_merge_when_ready peer=mac_app pid=1 session=s1 request={request}"
        ))
        .changed_at(secs.to_string())
        .build()
}

fn report(
    dir: &Path,
    filter: MergeClickHistoryFilter,
    rows: &[TaskFieldAuditRow],
) -> boss_protocol::MergeClickHistoryReport {
    let scope = item_scope();
    let window = Window {
        since_ms: filter.since_epoch_ms,
        until_ms: filter.until_epoch_ms,
    };
    let sources = Sources {
        journal_dir: Some(dir),
        legacy_ipc_dir: Some(&dir.join("ipc")),
    };
    let loaded = load(sources, window, &scope);
    assemble(filter, &scope, loaded, engine_requests_from_audit("task_a", rows))
}

#[test]
fn rapid_repeated_presses_are_distinct_clicks_even_while_in_flight() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({"surface": "board_card", "input": "pointer"})),
            record(T0 + 5, "c1", "sent", json!({"request_id": "r1"})),
            record(
                T0 + 120,
                "c2",
                "press",
                json!({"surface": "board_card", "input": "pointer"}),
            ),
            record(
                T0 + 121,
                "c2",
                "dropped",
                json!({"reason": "request_in_flight", "detail": "c1"}),
            ),
            record(
                T0 + 200,
                "c3",
                "press",
                json!({"surface": "board_card", "input": "keyboard"}),
            ),
            record(T0 + 201, "c3", "dropped", json!({"reason": "request_in_flight"})),
            record(
                T0 + 900,
                "c1",
                "reply",
                json!({"request_id": "r1", "reason": "accepted"}),
            ),
        ],
    );
    let report = report(
        dir.path(),
        MergeClickHistoryFilter::default(),
        &[receipt(T0 / 1000, "r1")],
    );
    assert_eq!(report.totals.clicks, 3);
    assert_eq!(report.totals.requests_sent, 1);
    assert_eq!(report.totals.engine_requests, 1);
    assert_eq!(report.totals.engine_requests_linked, 1);
    let outcomes: Vec<&str> = report.clicks.iter().map(|click| click.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        [
            "reply:accepted",
            "dropped:request_in_flight",
            "dropped:request_in_flight"
        ]
    );
    assert_eq!(report.clicks[0].engine_receipts, ["r1"]);
    assert_eq!(report.clicks[2].input.as_deref(), Some("keyboard"));
    assert_eq!(report.engine_requests[0].click_id.as_deref(), Some("c1"));
}

#[test]
fn disabled_presses_are_counted_apart_from_clicks() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(
                T0,
                "b1",
                "blocked_press",
                json!({"reason": "not_connected", "surface": "navigator_header"}),
            ),
            record(T0 + 10, "b2", "blocked_press", json!({"reason": "already_requested"})),
            record(T0 + 20, "c1", "press", json!({})),
            record(
                T0 + 21,
                "c1",
                "confirmation_shown",
                json!({"reason": "merge_when_ready"}),
            ),
            record(
                T0 + 25,
                "c1",
                "confirmation_cancelled",
                json!({"reason": "merge_when_ready"}),
            ),
        ],
    );
    let report = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(report.totals.clicks, 1);
    assert_eq!(report.totals.blocked_presses, 2);
    assert_eq!(report.totals.requests_sent, 0);
    assert_eq!(report.clicks[0].outcome, "blocked:not_connected");
    assert_eq!(report.clicks[2].outcome, "confirmation_cancelled:merge_when_ready");
}

#[test]
fn a_confirmation_resend_links_both_requests_to_one_click() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(
                T0 + 1,
                "c1",
                "confirmation_confirmed",
                json!({"reason": "merge_when_ready"}),
            ),
            record(T0 + 2, "c1", "sent", json!({"request_id": "r1"})),
            record(
                T0 + 300,
                "c1",
                "reply",
                json!({"request_id": "r1", "reason": "confirmation_required"}),
            ),
            record(
                T0 + 301,
                "c1",
                "confirmation_shown",
                json!({"reason": "open_revisions"}),
            ),
            record(
                T0 + 4000,
                "c1",
                "confirmation_confirmed",
                json!({"reason": "open_revisions"}),
            ),
            record(T0 + 4001, "c1", "sent", json!({"request_id": "r2"})),
            record(
                T0 + 4500,
                "c1",
                "reply",
                json!({"request_id": "r2", "reason": "accepted"}),
            ),
        ],
    );
    let rows = [receipt(T0 / 1000, "r1"), receipt((T0 + 4001) / 1000, "r2")];
    let report = report(dir.path(), MergeClickHistoryFilter::default(), &rows);
    assert_eq!(report.totals.clicks, 1);
    assert_eq!(report.totals.requests_sent, 2);
    assert_eq!(report.totals.engine_requests, 2);
    assert_eq!(report.totals.engine_requests_linked, 2);
    assert_eq!(report.clicks[0].request_ids, ["r1", "r2"]);
    assert_eq!(report.clicks[0].engine_receipts, ["r1", "r2"]);
}

#[test]
fn local_drops_send_failures_and_disconnects_keep_their_reason() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(T0 + 1, "c1", "dropped", json!({"reason": "no_pr"})),
            record(T0 + 10, "c2", "press", json!({})),
            record(T0 + 11, "c2", "send_failed", json!({"reason": "not_connected"})),
            record(T0 + 20, "c3", "press", json!({})),
            record(T0 + 21, "c3", "sent", json!({"request_id": "r3"})),
            record(
                T0 + 30,
                "c3",
                "connection_lost",
                json!({"detail": "engine disconnected"}),
            ),
        ],
    );
    let report = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    let outcomes: Vec<&str> = report.clicks.iter().map(|click| click.outcome.as_str()).collect();
    assert_eq!(
        outcomes,
        ["dropped:no_pr", "send_failed:not_connected", "connection_lost"]
    );
    assert_eq!(report.totals.requests_sent, 1);
    assert_eq!(report.totals.engine_requests, 0);
}

#[test]
fn records_from_before_a_restart_and_across_days_are_read_once() {
    let dir = tempfile::tempdir().unwrap();
    let late = T0 + DAY_MS / 2 + 3_600_000;
    let first = record(late - 10, "c1", "press", json!({"app_session": "before-restart"}));
    journal(
        dir.path(),
        &[
            first.clone(),
            record(late - 5, "c1", "sent", json!({"request_id": "r1"})),
        ],
    );
    // The relaunched app appends to the same file, and a replayed buffer
    // repeats a record already written; it must not double count.
    journal(
        dir.path(),
        &[
            first,
            record(late + 1, "", "session_started", json!({"app_session": "after-restart"})),
        ],
    );
    journal(
        dir.path(),
        &[record(
            late + DAY_MS,
            "c2",
            "press",
            json!({"app_session": "after-restart"}),
        )],
    );
    let report = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(report.totals.clicks, 2);
    assert_eq!(report.clicks[0].events.len(), 2);
    assert_eq!(report.coverage.journal_files_scanned, 2);
}

#[test]
fn recording_failures_and_disabled_periods_are_coverage_gaps() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            json!({"ts_epoch_ms": T0 + 500, "click_id": "", "event": "recording_gap", "gap_started_epoch_ms": T0 + 100, "detail": "2 records lost: disk full"}),
            json!({"ts_epoch_ms": T0 + 600, "click_id": "", "event": "recording_disabled"}),
            json!({"ts_epoch_ms": T0 + 900, "click_id": "", "event": "recording_enabled"}),
            "not json".into(),
        ],
    );
    let report = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    let kinds: Vec<&str> = report.coverage.gaps.iter().map(|gap| gap.kind.as_str()).collect();
    assert!(kinds.contains(&"recording_failed"), "{kinds:?}");
    assert!(kinds.contains(&"recording_disabled"), "{kinds:?}");
    assert_eq!(report.coverage.unparseable_lines, 1);
    let failed = report
        .coverage
        .gaps
        .iter()
        .find(|gap| gap.kind == "recording_failed")
        .unwrap();
    assert_eq!(failed.from_epoch_ms, Some(T0 + 100));
}

#[test]
fn legacy_merge_diagnostics_fill_in_before_the_journal_and_skip_other_ipc() {
    let dir = tempfile::tempdir().unwrap();
    let ipc = dir.path().join("ipc");
    let earlier = T0 - 3_600_000;
    let legacy = |ts: i64, kind: &str, request: &str, body: Value| json!({"ts_epoch_ms": ts, "direction": "app", "request_id": request, "kind": kind, "body": body});
    write_lines(
        &ipc,
        &format!("ipc-{}.jsonl", utc_day(earlier)),
        &[
            legacy(
                earlier,
                "merge_button_clicked",
                "",
                json!({"work_item_id": "task_a", "surface": "board_card"}),
            ),
            legacy(
                earlier + 1,
                "merge_request_scheduled",
                "r0",
                json!({"work_item_id": "task_a", "type": "merge_when_ready"}),
            ),
            legacy(
                earlier + 2,
                "merge_request_sent",
                "r0",
                json!({"work_item_id": "task_a"}),
            ),
            legacy(
                earlier + 50,
                "merge_reply",
                "r0",
                json!({"type": "merge_when_ready_accepted", "action": "armed"}),
            ),
            legacy(earlier + 60, "list_tasks", "x", json!({"secret": "unrelated"})),
            json!("{\"kind\":\"list_tasks\" broken"),
            legacy(
                earlier + 70,
                "merge_button_clicked",
                "",
                json!({"work_item_id": "task_a", "surface": "board_card"}),
            ),
            legacy(
                earlier + 71,
                "merge_click_dropped",
                "",
                json!({"work_item_id": "task_a", "reason": "request_in_flight"}),
            ),
            // An unmatched IPC-only press remains evidence after the journal starts.
            legacy(T0 + 5, "merge_button_clicked", "", json!({"work_item_id": "task_a"})),
        ],
    );
    journal(dir.path(), &[record(T0, "c1", "press", json!({}))]);
    let report = report(
        dir.path(),
        MergeClickHistoryFilter::default(),
        &[receipt(earlier / 1000, "r0")],
    );
    assert_eq!(report.totals.clicks, 1);
    assert_eq!(report.totals.legacy_clicks, 3);
    assert_eq!(report.coverage.unparseable_lines, 0);
    let legacy_clicks: Vec<_> = report
        .clicks
        .iter()
        .filter(|click| click.source == "legacy_ipc")
        .collect();
    assert!(legacy_clicks.iter().all(|click| click.certainty == "inferred"));
    assert_eq!(legacy_clicks[0].request_ids, ["r0"]);
    assert_eq!(legacy_clicks[0].outcome, "reply:merge_when_ready_accepted");
    assert_eq!(legacy_clicks[1].outcome, "click_dropped:request_in_flight");
    assert_eq!(report.totals.engine_requests_linked, 1);
    let text = serde_json::to_string(&report).unwrap();
    assert!(!text.contains("unrelated"));
    let kinds: Vec<&str> = report.coverage.gaps.iter().map(|gap| gap.kind.as_str()).collect();
    assert!(
        kinds.contains(&"before_journal") && kinds.contains(&"legacy_inferred"),
        "{kinds:?}"
    );
}

#[test]
fn scope_window_and_limit_narrow_the_report_and_say_so() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(T0 + 10, "c2", "press", json!({})),
            record(T0 + 20, "c3", "press", json!({})),
            record(
                T0 + 30,
                "other",
                "press",
                json!({"work_item_id": "task_b", "pr_url": "https://github.com/o/r/pull/1"}),
            ),
            record(T0 + 40, "c4", "press", json!({"work_item_id": "task_rev"})),
        ],
    );
    let filter = MergeClickHistoryFilter::builder()
        .since_epoch_ms(T0 + 5)
        .limit(2)
        .build();
    let report = report(dir.path(), filter, &[receipt(T0 / 1000 - 10, "early")]);
    // c4 names another item but the same PR, so the PR scope keeps it.
    let ids: Vec<&str> = report.clicks.iter().map(|click| click.click_id.as_str()).collect();
    assert_eq!(ids, ["c3", "c4"]);
    assert_eq!(report.matching_clicks, 3);
    assert!(report.truncated);
    assert_eq!(report.totals.clicks, 3);
    assert_eq!(report.totals.engine_requests, 0);
}

#[test]
fn a_missing_journal_is_reported_not_silently_empty() {
    let unavailable = assemble(
        MergeClickHistoryFilter::default(),
        &item_scope(),
        load(Sources::default(), Window::default(), &item_scope()),
        Vec::new(),
    );
    assert_eq!(unavailable.coverage.gaps[0].kind, "journal_unavailable");
    let dir = tempfile::tempdir().unwrap();
    let report = report(
        dir.path(),
        MergeClickHistoryFilter::default(),
        &[receipt(T0 / 1000, "r1")],
    );
    let kinds: Vec<&str> = report.coverage.gaps.iter().map(|gap| gap.kind.as_str()).collect();
    assert!(
        kinds.contains(&"journal_empty") && kinds.contains(&"unlinked_engine_requests"),
        "{kinds:?}"
    );
}

#[test]
fn receipts_ignore_other_lifecycle_events() {
    let mut armed = receipt(100, "r1");
    armed.new_value = Some(json!({"event": "armed"}).to_string());
    let requests = engine_requests_from_audit("task_a", &[receipt(200, "r2"), armed]);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].request_id.as_deref(), Some("r2"));
    assert_eq!(requests[0].received_at_epoch_ms, 200_000);
    assert_eq!(requests[0].head_sha.as_deref(), Some("abc123"));
}

#[test]
fn pr_references_normalise_to_owner_repo_number() {
    assert_eq!(pr_label(PR).as_deref(), Some("spinyfin/mono#5153"));
    assert_eq!(pr_label("spinyfin/mono#5153").as_deref(), Some("spinyfin/mono#5153"));
    assert_eq!(pr_label(&format!("{PR}/files")).as_deref(), Some("spinyfin/mono#5153"));
    assert_eq!(pr_label("5153"), None);
    assert_eq!(pr_label("mono#5153"), None);
}

#[test]
fn utc_days_follow_the_calendar() {
    assert_eq!(utc_day(0), "1970-01-01");
    assert_eq!(utc_day(T0), "2026-12-17");
    assert_eq!(utc_day(951_782_400_000), "2000-02-29");
    assert_eq!(journal_file_name(T0), "merge-clicks-2026-12-17.jsonl");
}

#[test]
fn press_window_keeps_later_replies_and_flag_gaps_from_prior_days() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(T0 + 1, "c1", "sent", json!({"request_id": "r1"})),
            record(T0 + 2, "", "recording_disabled", json!({})),
        ],
    );
    journal(
        dir.path(),
        &[
            record(
                T0 + 3 * DAY_MS,
                "c1",
                "reply",
                json!({"request_id": "r1", "reason": "accepted"}),
            ),
            record(T0 + 3 * DAY_MS + 1, "", "recording_enabled", json!({})),
        ],
    );
    let first = report(
        dir.path(),
        MergeClickHistoryFilter::builder()
            .since_epoch_ms(T0)
            .until_epoch_ms(T0 + 100)
            .build(),
        &[],
    );
    assert_eq!(first.clicks[0].outcome, "reply:accepted");
    let later = report(
        dir.path(),
        MergeClickHistoryFilter::builder()
            .since_epoch_ms(T0 + 3 * DAY_MS - 10)
            .until_epoch_ms(T0 + 3 * DAY_MS + 100)
            .build(),
        &[],
    );
    assert!(later.clicks.is_empty(), "a reply must not fabricate a new press");
    let gap = later
        .coverage
        .gaps
        .iter()
        .find(|gap| gap.kind == "recording_disabled")
        .unwrap();
    assert_eq!(gap.from_epoch_ms, Some(T0 + 2));
    assert_eq!(gap.until_epoch_ms, Some(T0 + 3 * DAY_MS + 1));
}

#[test]
fn orphan_reply_is_uncertain_and_does_not_count_as_a_press() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[record(T0, "orphan", "reply", json!({"reason": "accepted"}))],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(result.totals.clicks, 0);
    assert_eq!(result.clicks[0].certainty, "press_missing");
}

#[test]
fn legacy_events_without_a_press_remain_visible_without_inventing_clicks() {
    let dir = tempfile::tempdir().unwrap();
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "request_id": "r1", "kind": "merge_request_sent",
               "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 1, "request_id": "r1", "kind": "merge_reply",
               "body": {"work_item_id": "task_a", "type": "merge_when_ready_accepted"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(result.totals.legacy_clicks, 0);
    assert_eq!(result.clicks[0].certainty, "press_missing");
    assert_eq!(result.clicks[0].request_ids, ["r1"]);
    assert!(result.coverage.gaps.iter().any(|gap| gap.kind == "missing_press"));
}

#[test]
fn a_new_app_session_closes_an_old_disabled_interval() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "", "recording_disabled", json!({})),
            record(T0 + 100, "", "session_started", json!({"app_session": "restarted"})),
            record(T0 + 101, "after-restart", "press", json!({"app_session": "restarted"})),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    let gap = result
        .coverage
        .gaps
        .iter()
        .find(|gap| gap.kind == "recording_disabled")
        .unwrap();
    assert_eq!(gap.until_epoch_ms, Some(T0 + 100));
    assert_eq!(result.totals.clicks, 1);
}

#[test]
fn recovery_append_order_does_not_duplicate_ipc_presses_or_hide_later_evidence() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0 + 100, "", "recording_gap", json!({"gap_started_epoch_ms": T0})),
            record(T0, "buffered", "press", json!({})),
            record(T0 + 1, "buffered", "sent", json!({"request_id": "shared"})),
            record(T0 + 200, "cancelled", "press", json!({})),
            record(T0 + 201, "cancelled", "confirmation_cancelled", json!({})),
        ],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_request_sent", "request_id": "shared", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 200, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "cancelled"}}),
            // The old item-based IPC grouping can attach a resend to a
            // different press; the explicit click ID must take precedence.
            json!({"ts_epoch_ms": T0 + 202, "kind": "merge_request_scheduled", "request_id": "shared", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 300, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "ipc-only"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(result.coverage.journal_starts_at_epoch_ms, Some(T0));
    assert_eq!(result.totals.clicks, 2);
    assert_eq!(result.totals.legacy_clicks, 1);
    assert_eq!(result.totals.requests_sent, 1);
    assert_eq!(result.clicks.len(), 3);
    let cancelled = result
        .clicks
        .iter()
        .find(|click| click.click_id == "cancelled")
        .unwrap();
    assert_eq!(
        cancelled
            .events
            .iter()
            .filter(|event| event.event == "press" || event.event == "legacy_button_clicked")
            .count(),
        1,
        "a journal press is the equivalent of IPC button_clicked"
    );
    assert!(
        cancelled.request_ids.is_empty(),
        "an inferred IPC grouping cannot steal another journal click's request"
    );
    let later = report(
        dir.path(),
        MergeClickHistoryFilter::builder().since_epoch_ms(T0 + 250).build(),
        &[],
    );
    assert_eq!(later.totals.legacy_clicks, 1);
    assert!(later.coverage.gaps.iter().any(|gap| gap.kind == "legacy_inferred"));
}

#[test]
fn failed_session_tail_remains_uncertain_after_restart_and_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let journal_dir = dir.path().join("diagnostics");
    journal(
        &journal_dir,
        &[
            record(T0, "", "session_started", json!({"app_session": "old"})),
            record(T0 + 1, "", "session_checkpoint", json!({"app_session": "old"})),
            // No record for the failed disabled press survives in the journal.
            record(T0 + 100, "", "session_started", json!({"app_session": "new"})),
            record(T0 + 101, "blocked", "blocked_press", json!({"app_session": "new"})),
        ],
    );
    write_lines(
        &dir.path().join("diagnostics.merge-click-failures"),
        "merge-click-failure-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0 + 10, "click_id": "", "event": "recording_gap", "app_session": "old", "seq": 4,
            "gap_started_epoch_ms": T0 + 10, "detail": "Journal write failed before restart"}),
        ],
    );
    let filter = MergeClickHistoryFilter::builder()
        .since_epoch_ms(T0 + 5)
        .until_epoch_ms(T0 + 50)
        .build();
    let result = report(&journal_dir, filter.clone(), &[]);
    assert_eq!(result.totals.clicks, 0);
    assert_eq!(result.totals.requests_sent, 0);
    assert!(result.coverage.gaps.iter().any(|gap| gap.kind == "recording_failed"));
    // Even if the independent destination failed too, the last durable
    // session checkpoint does not certify an unwritten tail.
    std::fs::remove_dir_all(dir.path().join("diagnostics.merge-click-failures")).unwrap();
    let result = report(&journal_dir, filter, &[]);
    assert!(
        result
            .coverage
            .gaps
            .iter()
            .any(|gap| gap.kind == "unverified_session_tail")
    );
    assert!(result.engine_requests.is_empty());
}

#[test]
fn ipc_press_with_only_later_journal_events_is_counted_once_as_inferred() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[record(
            T0 + 1,
            "partial",
            "sent",
            json!({"request_id": "partial-request"}),
        )],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "partial"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_request_sent", "request_id": "partial-request", "body": {"work_item_id": "task_a"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(result.totals.clicks, 0);
    assert_eq!(result.totals.legacy_clicks, 1);
    assert_eq!(result.totals.requests_sent, 1);
    assert_eq!(result.clicks.len(), 1);
    assert_eq!(result.clicks[0].pressed_at_epoch_ms, T0);
    assert_eq!(result.clicks[0].certainty, "inferred");
}

#[test]
fn disconnected_send_is_not_counted_as_sent() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(T0 + 1, "c1", "scheduled", json!({"request_id": "r-offline"})),
            record(T0 + 2, "c1", "send_failed", json!({"reason": "not_connected"})),
        ],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "c1"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_request_scheduled", "request_id": "r-offline", "body": {"work_item_id": "task_a"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(result.totals.requests_sent, 0);
    assert!(result.clicks[0].request_ids.is_empty());
    assert_eq!(result.clicks[0].outcome, "send_failed:not_connected");
}

#[test]
fn journal_press_with_matching_ipc_does_not_claim_legacy_inference() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(T0 + 1, "c1", "sent", json!({"request_id": "r1"})),
        ],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "c1"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_request_sent", "request_id": "r1", "body": {"work_item_id": "task_a"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert_eq!(result.totals.clicks, 1);
    assert_eq!(result.totals.legacy_clicks, 0);
    assert_eq!(result.totals.requests_sent, 1);
    assert!(
        result.coverage.gaps.iter().all(|gap| gap.kind != "legacy_inferred"),
        "{:?}",
        result.coverage.gaps
    );
    assert!(
        result.clicks[0]
            .events
            .iter()
            .all(|event| !event.event.starts_with("legacy_")),
        "{:?}",
        result.clicks[0].events
    );
}

#[test]
fn recovered_write_failure_does_not_stay_open_in_later_windows() {
    let dir = tempfile::tempdir().unwrap();
    let journal_dir = dir.path().join("diagnostics");
    journal(
        &journal_dir,
        &[
            record(T0, "", "session_started", json!({"app_session": "old"})),
            json!({"ts_epoch_ms": T0 + 50, "click_id": "", "event": "recording_gap", "app_session": "old", "seq": 0,
                "gap_started_epoch_ms": T0 + 10, "detail": "recovered"}),
            record(T0 + 100, "", "session_started", json!({"app_session": "new"})),
            record(T0 + 101, "after", "press", json!({"app_session": "new"})),
        ],
    );
    write_lines(
        &dir.path().join("diagnostics.merge-click-failures"),
        "merge-click-failure-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0 + 10, "click_id": "", "event": "recording_gap", "app_session": "old", "seq": 4,
            "gap_started_epoch_ms": T0 + 10, "detail": "Journal write failed before restart"}),
        ],
    );
    let during = report(
        &journal_dir,
        MergeClickHistoryFilter::builder()
            .since_epoch_ms(T0)
            .until_epoch_ms(T0 + 80)
            .build(),
        &[],
    );
    let failed = during
        .coverage
        .gaps
        .iter()
        .find(|gap| gap.kind == "recording_failed")
        .unwrap();
    assert_eq!(failed.from_epoch_ms, Some(T0 + 10));
    assert_eq!(failed.until_epoch_ms, Some(T0 + 50));
    let later = report(
        &journal_dir,
        MergeClickHistoryFilter::builder().since_epoch_ms(T0 + 90).build(),
        &[],
    );
    assert!(
        later.coverage.gaps.iter().all(|gap| gap.kind != "recording_failed"),
        "{:?}",
        later.coverage.gaps
    );
}

#[test]
fn item_scope_keeps_clicks_on_an_earlier_pr_only_for_requested_items() {
    let item = Scope {
        requested_work_item_ids: ["task_a".to_owned()].into(),
        work_item_ids: ["task_a".to_owned(), "task_b".to_owned()].into(),
        prs: [pr_label(PR).unwrap()].into(),
        pr_exclusive: false,
    };
    assert!(item.matches(Some("task_a"), Some("https://github.com/spinyfin/mono/pull/1")));
    assert!(item.matches(Some("task_a"), Some(PR)));
    assert!(item.matches(Some("task_b"), Some(PR)));
    assert!(
        !item.matches(Some("task_b"), Some("https://github.com/spinyfin/mono/pull/99")),
        "a PR-discovered item must not match clicks on an unrelated PR"
    );
    assert!(
        item.matches(Some("task_b"), None),
        "a PR-discovered item without a PR URL still matches legacy clicks"
    );
    let pr = Scope {
        pr_exclusive: true,
        ..item.clone()
    };
    assert!(!pr.matches(Some("task_a"), Some("https://github.com/spinyfin/mono/pull/1")));
    assert!(!pr.matches(Some("task_b"), Some("https://github.com/spinyfin/mono/pull/99")));
    assert!(pr.matches(Some("task_a"), Some(PR)));
    assert!(pr.matches(Some("task_b"), Some(PR)));
}

#[test]
fn surviving_shown_event_keeps_ipc_only_confirmation_answer() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(
                T0 + 1,
                "c1",
                "confirmation_shown",
                json!({"reason": "merge_when_ready"}),
            ),
        ],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "c1"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_confirmation_shown", "body": {"work_item_id": "task_a", "dialog": "merge_when_ready"}}),
            json!({"ts_epoch_ms": T0 + 2, "kind": "merge_confirmation_answer", "body": {"work_item_id": "task_a", "dialog": "merge_when_ready", "answer": "cancel"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    let legacy_events: Vec<_> = result.clicks[0]
        .events
        .iter()
        .filter(|event| event.event.starts_with("legacy_"))
        .collect();
    assert_eq!(legacy_events.len(), 1, "{:?}", result.clicks[0].events);
    assert_eq!(legacy_events[0].event, "legacy_confirmation_answer");
    assert_eq!(legacy_events[0].reason.as_deref(), Some("cancel"));
    assert_eq!(legacy_events[0].detail.as_deref(), Some("merge_when_ready"));
}

#[test]
fn two_dialogs_on_one_click_match_answer_and_dialog_without_double_absorbing() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(
                T0 + 1,
                "c1",
                "confirmation_shown",
                json!({"reason": "merge_when_ready"}),
            ),
            record(
                T0 + 2,
                "c1",
                "confirmation_confirmed",
                json!({"reason": "merge_when_ready"}),
            ),
            record(T0 + 3, "c1", "requested", json!({"reason": "button"})),
            record(T0 + 4, "c1", "scheduled", json!({"request_id": "r1"})),
            record(T0 + 5, "c1", "sent", json!({"request_id": "r1"})),
            record(
                T0 + 20,
                "c1",
                "reply",
                json!({"request_id": "r1", "reason": "confirmation_required"}),
            ),
            record(
                T0 + 21,
                "c1",
                "confirmation_shown",
                json!({"request_id": "r1", "reason": "open_revisions"}),
            ),
            // Journal lost the open_revisions cancel answer.
            record(T0 + 100, "c2", "press", json!({})),
            record(
                T0 + 101,
                "c2",
                "confirmation_confirmed",
                json!({"reason": "merge_when_ready"}),
            ),
        ],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "c1"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_confirmation_shown", "body": {"work_item_id": "task_a", "dialog": "merge_when_ready"}}),
            json!({"ts_epoch_ms": T0 + 2, "kind": "merge_confirmation_answer", "body": {"work_item_id": "task_a", "dialog": "merge_when_ready", "answer": "confirm"}}),
            json!({"ts_epoch_ms": T0 + 3, "kind": "merge_request_started", "body": {"work_item_id": "task_a", "origin": "button"}}),
            json!({"ts_epoch_ms": T0 + 3, "kind": "merge_awaiting_reply", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 4, "kind": "merge_request_scheduled", "request_id": "r1", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 5, "kind": "merge_request_sent", "request_id": "r1", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 20, "kind": "merge_reply", "request_id": "r1", "body": {"work_item_id": "task_a", "type": "merge_confirmation_required"}}),
            json!({"ts_epoch_ms": T0 + 21, "kind": "merge_confirmation_accepted", "request_id": "r1", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 25, "kind": "merge_confirmation_answer", "request_id": "r1", "body": {"work_item_id": "task_a", "dialog": "open_revisions", "answer": "cancel"}}),
            // Two IPC answers on c2 against one journal answer: the second must survive.
            json!({"ts_epoch_ms": T0 + 100, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "c2"}}),
            json!({"ts_epoch_ms": T0 + 101, "kind": "merge_confirmation_answer", "body": {"work_item_id": "task_a", "dialog": "merge_when_ready", "answer": "confirm"}}),
            json!({"ts_epoch_ms": T0 + 102, "kind": "merge_confirmation_answer", "body": {"work_item_id": "task_a", "dialog": "merge_when_ready", "answer": "confirm"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    let c1 = result.clicks.iter().find(|click| click.click_id == "c1").unwrap();
    let c1_legacy: Vec<_> = c1
        .events
        .iter()
        .filter(|event| event.event.starts_with("legacy_"))
        .collect();
    assert_eq!(c1_legacy.len(), 1, "{:?}", c1.events);
    assert_eq!(c1_legacy[0].event, "legacy_confirmation_answer");
    assert_eq!(c1_legacy[0].reason.as_deref(), Some("cancel"));
    assert_eq!(c1_legacy[0].detail.as_deref(), Some("open_revisions"));

    let c2 = result.clicks.iter().find(|click| click.click_id == "c2").unwrap();
    let c2_legacy: Vec<_> = c2
        .events
        .iter()
        .filter(|event| event.event.starts_with("legacy_"))
        .collect();
    assert_eq!(c2_legacy.len(), 1, "{:?}", c2.events);
    assert_eq!(c2_legacy[0].event, "legacy_confirmation_answer");
    assert_eq!(c2_legacy[0].ts_epoch_ms, T0 + 102);
}

#[test]
fn settled_from_intent_and_awaiting_reply_deduplicate_against_journal() {
    let dir = tempfile::tempdir().unwrap();
    journal(
        dir.path(),
        &[
            record(T0, "c1", "press", json!({})),
            record(T0 + 1, "c1", "requested", json!({"reason": "button"})),
            record(T0 + 2, "c1", "scheduled", json!({"request_id": "r1"})),
            record(T0 + 3, "c1", "sent", json!({"request_id": "r1"})),
            record(
                T0 + 40,
                "c1",
                "settled",
                json!({"request_id": "r1", "detail": "intent-1"}),
            ),
        ],
    );
    write_lines(
        &dir.path().join("ipc"),
        "ipc-2026-12-17.jsonl",
        &[
            json!({"ts_epoch_ms": T0, "kind": "merge_button_clicked", "body": {"work_item_id": "task_a", "click_id": "c1"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_request_started", "body": {"work_item_id": "task_a", "origin": "button"}}),
            json!({"ts_epoch_ms": T0 + 1, "kind": "merge_awaiting_reply", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 2, "kind": "merge_request_scheduled", "request_id": "r1", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 3, "kind": "merge_request_sent", "request_id": "r1", "body": {"work_item_id": "task_a"}}),
            json!({"ts_epoch_ms": T0 + 40, "kind": "merge_settled_from_intent", "request_id": "r1", "body": {"work_item_id": "task_a", "intent_id": "intent-1"}}),
        ],
    );
    let result = report(dir.path(), MergeClickHistoryFilter::default(), &[]);
    assert!(
        result.clicks[0]
            .events
            .iter()
            .all(|event| !event.event.starts_with("legacy_")),
        "{:?}",
        result.clicks[0].events
    );
}
