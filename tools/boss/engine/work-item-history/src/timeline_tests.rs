use boss_engine_storage_values::work_item_history::{
    HistoryAuditRow, HistoryExecutionRecord, HistoryRunRecord, HistoryTaskRecord, WorkItemHistorySnapshot,
};
use boss_protocol::{WorkItemHistory, WorkItemHistoryEvent, WorkItemHistoryEventKind as Kind};
use serde_json::json;

use crate::{WorkItemHistoryBuildOptions, build_work_item_history_with};

const PR: &str = "https://github.com/spinyfin/mono/pull/5428";
/// 2026-12-23T11:00:00Z.
const T0: i64 = 1_798_023_600;

fn root() -> HistoryTaskRecord {
    HistoryTaskRecord::builder()
        .id("wrk_root")
        .kind("chore")
        .name("Show run starts")
        .status("done")
        .created_at(T0.to_string())
        .updated_at(T0.to_string())
        .created_via("test")
        .pr_url(PR)
        .build()
}

/// One merge ledger row; ids are assigned in the order given.
fn ledger(rows: &[(i64, &str, &str)]) -> Vec<HistoryAuditRow> {
    rows.iter()
        .enumerate()
        .map(|(index, &(at, event, reason))| {
            HistoryAuditRow::builder()
                .id(index as i64 + 1)
                .work_item_id("wrk_root")
                .property("merge_intent")
                .new_value(json!({"event": event, "pr_url": PR}).to_string())
                .actor(if event == "requested" { "human" } else { "engine" })
                .changed_at((T0 + at).to_string())
                .basis(if event == "requested" {
                    "rpc:merge peer=mac_app"
                } else {
                    "test"
                })
                .reason_code(reason)
                .build()
        })
        .collect()
}

fn build(snapshot: &WorkItemHistorySnapshot, plain_timeline: bool) -> WorkItemHistory {
    build_work_item_history_with(
        snapshot,
        WorkItemHistoryBuildOptions {
            estimate_usd: false,
            generated_at_epoch_s: T0 + 100_000,
            attempt_story: true,
            plain_timeline,
        },
    )
}

fn snapshot(audit_rows: Vec<HistoryAuditRow>) -> WorkItemHistorySnapshot {
    WorkItemHistorySnapshot::builder()
        .requested_work_item_id("wrk_root")
        .root(root())
        .audit_rows(audit_rows)
        .build()
}

/// Titles of the ledger's events, oldest first.
fn titles(rows: &[(i64, &str, &str)]) -> Vec<String> {
    build(&snapshot(ledger(rows)), true)
        .events
        .into_iter()
        .filter(|e| !matches!(e.kind, Kind::WorkItemCreated | Kind::PrOpened))
        .map(|e| e.title)
        .collect()
}

/// Each folded row as "event (reason)", from the event's records.
fn steps(event: &WorkItemHistoryEvent) -> Vec<String> {
    event.metadata["merge_records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| format!("{} ({})", r["event"].as_str().unwrap(), r["reason"].as_str().unwrap()))
        .collect()
}

/// One Merge press that recorded seven ledger rows.
const REPORTED: &[(i64, &str, &str)] = &[
    (3180, "requested", "merge_when_ready"),
    (3180, "merge_attempted", "direct_merge"),
    (3181, "accepted", "active"),
    (3181, "enqueued", "github_accepted"),
    (3181, "deferred", "waiting_for_queue"),
    (4440, "merged", "merged"),
    (4440, "merged", "merged"),
];

#[test]
fn one_press_reads_as_asked_queued_merged() {
    assert_eq!(
        titles(REPORTED),
        [
            "You asked to merge when ready: PR #5428",
            "Added to the merge queue: PR #5428",
            "Pull request merged: PR #5428",
        ]
    );
    let history = build(&snapshot(ledger(REPORTED)), true);
    let merged = history.events.iter().find(|e| e.kind == Kind::PrMerged).unwrap();
    assert_eq!(steps(merged), ["merged (merged)", "merged (merged)"]);
    assert_eq!(merged.links[0].target, PR);
    let asked = history.events.iter().find(|e| e.kind == Kind::MergeRequested).unwrap();
    assert_eq!(
        steps(asked),
        [
            "requested (merge_when_ready)",
            "merge_attempted (direct_merge)",
            "accepted (active)"
        ]
    );
}

#[test]
fn events_in_one_second_keep_their_recorded_order() {
    let rows = [
        (10, "dequeued", "checks_failed"),
        (10, "enqueued", "trunk_resubmitted"),
        (10, "disarm_failed", "timeout"),
        (10, "merged", "merged"),
    ];
    assert_eq!(
        titles(&rows),
        [
            "Removed from the merge queue (required checks failed): PR #5428",
            "Added to the merge queue: PR #5428",
            "Could not withdraw the merge request: PR #5428",
            "Pull request merged: PR #5428",
        ]
    );
}

#[test]
fn a_cancelled_and_repeated_request_stays_two_requests() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (0, "accepted", "active"),
        (30, "cleared", "changes_requested"),
        (900, "requested", "merge_when_ready"),
        (900, "accepted", "active"),
        (900, "enqueued", "github_accepted"),
        (2000, "merged", "merged"),
    ];
    assert_eq!(
        titles(&rows),
        [
            "You asked to merge when ready: PR #5428",
            "Boss engine cancelled merging PR #5428 — changes were requested",
            "You asked to merge when ready: PR #5428",
            "Added to the merge queue: PR #5428",
            "Pull request merged: PR #5428",
        ]
    );
}

#[test]
fn removal_from_the_queue_then_a_successful_merge() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (1, "enqueued", "trunk_accepted"),
        (1, "attempt_recorded", "trunk_submission_pending"),
        (600, "dequeued", "failed"),
        (601, "dequeued", "failed"),
        (900, "enqueued", "trunk_resubmitted"),
        (1500, "merged", "merged"),
    ];
    assert_eq!(
        titles(&rows),
        [
            "You asked to merge when ready: PR #5428",
            "Added to the merge queue: PR #5428",
            "Removed from the merge queue (required checks failed): PR #5428",
            "Added to the merge queue: PR #5428",
            "Pull request merged: PR #5428",
        ]
    );
}

/// The writer records the same rows whether or not the merge had to wait, so
/// neither the wording nor the queue entry depends on how long it took.
#[test]
fn a_quick_merge_keeps_its_queue_entry() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (0, "merge_attempted", "direct_merge"),
        (2, "enqueued", "github_accepted"),
        (5, "merged", "merged"),
    ];
    assert_eq!(
        titles(&rows),
        [
            "You asked to merge when ready: PR #5428",
            "Added to the merge queue: PR #5428",
            "Pull request merged: PR #5428",
        ]
    );
}

#[test]
fn combined_rows_stay_individually_recoverable() {
    let mut rows = ledger(&[(0, "merged", "merged"), (7, "merged", "github")]);
    for (row, (intent, head, basis)) in rows
        .iter_mut()
        .zip([("intent-a", "aaa", "first_path"), ("intent-b", "bbb", "second_path")])
    {
        row.new_value =
            Some(json!({"event": "merged", "pr_url": PR, "intent_id": intent, "head_sha": head}).to_string());
        row.basis = basis.into();
        row.detail = Some(format!("seen by {basis}"));
    }
    let history = build(&snapshot(rows), true);
    let merged: Vec<_> = history.events.iter().filter(|e| e.kind == Kind::PrMerged).collect();
    assert_eq!(merged.len(), 1);
    assert_eq!(
        merged[0].metadata["merge_records"],
        json!([
            {"audit_id": 1, "time": T0, "actor": "engine", "event": "merged", "reason": "merged",
             "basis": "first_path", "intent_id": "intent-a", "head_sha": "aaa", "detail": "seen by first_path"},
            {"audit_id": 2, "time": T0 + 7, "actor": "engine", "event": "merged", "reason": "github",
             "basis": "second_path", "intent_id": "intent-b", "head_sha": "bbb", "detail": "seen by second_path"},
        ])
    );
}

#[test]
fn a_retired_submission_that_is_rearmed_is_not_a_cancellation() {
    for retired_as in ["head_advanced", "merge_conflict", "disarm_pending"] {
        let rows = [
            (0, "requested", "merge_when_ready"),
            (0, "accepted", "active"),
            (1, "enqueued", "github_accepted"),
            (600, "attempt_ended", retired_as),
            (900, "enqueued", "github_accepted"),
            (1500, "merged", "merged"),
            (1500, "merged", "merged"),
        ];
        assert_eq!(
            titles(&rows),
            [
                "You asked to merge when ready: PR #5428",
                "Added to the merge queue: PR #5428",
                "Pull request merged: PR #5428",
            ],
            "{retired_as}"
        );
        // Nothing has followed yet: the standing request is still not cancelled.
        assert_eq!(
            titles(&rows[..4]),
            [
                "You asked to merge when ready: PR #5428",
                "Added to the merge queue: PR #5428",
            ],
            "{retired_as}"
        );
    }
}

#[test]
fn a_retired_submission_is_worded_for_what_happened() {
    let trunk = [
        (0, "requested", "merge_when_ready"),
        (0, "accepted", "active"),
        (1, "attempt_recorded", "trunk_submission_pending"),
        (600, "attempt_ended", "exhausted"),
    ];
    assert_eq!(
        titles(&trunk),
        [
            "You asked to merge when ready: PR #5428",
            "Merge queue attempt stopped (exhausted): PR #5428",
        ]
    );
    // The request's own end is what cancels it.
    let cleared = [&trunk[..], &[(601, "cleared", "changes_requested")]].concat();
    assert_eq!(
        titles(&cleared),
        [
            "You asked to merge when ready: PR #5428",
            "Boss engine cancelled merging PR #5428 — changes were requested",
        ]
    );
    let withdrawn = [&trunk[..], &[(601, "cleared", "withdrawn_by_user")]].concat();
    assert_eq!(
        titles(&withdrawn),
        [
            "You asked to merge when ready: PR #5428",
            "Merge cancelled: PR #5428 — you withdrew the request",
        ]
    );
}

#[test]
fn a_second_press_keeps_the_earlier_wait() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (0, "deferred", "waiting_for_checks"),
        (300, "requested", "merge_when_ready"),
    ];
    assert_eq!(
        titles(&rows),
        [
            "You asked to merge when ready: PR #5428",
            "Merge waited 5m for required checks: PR #5428",
            "You asked to merge: PR #5428",
        ]
    );
}

#[test]
fn only_a_wait_that_lasted_is_shown() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (0, "deferred", "waiting_for_checks"),
        (30, "deferred", "waiting_for_mergeability"),
        (750, "enqueued", "github_accepted"),
    ];
    assert_eq!(
        titles(&rows),
        [
            "You asked to merge when ready: PR #5428",
            "Merge waited 12m for GitHub to report mergeability: PR #5428",
            "Added to the merge queue: PR #5428",
        ]
    );
}

#[test]
fn an_unknown_ledger_event_is_neutral() {
    let history = build(&snapshot(ledger(&[(0, "teleported", "why")])), true);
    let event = history.events.iter().find(|e| e.kind == Kind::MergeNote).unwrap();
    assert_eq!(event.title, "Merge record: teleported: PR #5428");
}

#[test]
fn switched_off_the_ledger_shows_one_event_per_row() {
    let history = build(&snapshot(ledger(REPORTED)), false);
    let ledger_events = history.events.iter().filter(|e| e.id.starts_with("audit:")).count();
    assert_eq!(ledger_events, REPORTED.len());
}

#[test]
fn review_run_starts_fold_and_implementation_starts_do_not() {
    let run = |id: &str, kind: &str| {
        (
            HistoryExecutionRecord::builder()
                .id(format!("exec_{id}"))
                .work_item_id("wrk_root")
                .kind(kind)
                .status("completed")
                .created_at(T0.to_string())
                .build(),
            HistoryRunRecord::builder()
                .id(format!("run_{id}"))
                .execution_id(format!("exec_{id}"))
                .work_item_id("wrk_root")
                .execution_kind(kind)
                .status("completed")
                .created_at(T0.to_string())
                .started_at(T0.to_string())
                .finished_at((T0 + 60).to_string())
                .build(),
        )
    };
    let kinds = [
        ("chore_implementation", false),
        ("revision_implementation", false),
        ("ci_remediation", false),
        ("conflict_resolution", false),
        ("pr_review", true),
        ("pr_review_guide", true),
    ];
    for still_running in [false, true] {
        let (executions, mut runs): (Vec<_>, Vec<_>) = kinds
            .iter()
            .enumerate()
            .map(|(index, (kind, _))| run(&index.to_string(), kind))
            .unzip();
        if still_running {
            for run in &mut runs {
                run.status = "running".into();
                run.finished_at = None;
            }
        }
        let snapshot = WorkItemHistorySnapshot::builder()
            .requested_work_item_id("wrk_root")
            .root(root())
            .executions(executions)
            .runs(runs)
            .build();
        let folds = |plain| {
            build(&snapshot, plain)
                .events
                .into_iter()
                .filter(|e| e.kind == Kind::RunStarted)
                .map(|e| {
                    let kind = e.metadata["execution_kind"].as_str().unwrap().to_owned();
                    (kind, e.metadata.contains_key("folds_into_finish"))
                })
                .collect::<std::collections::BTreeMap<_, _>>()
        };
        let expected = kinds.map(|(kind, folded)| (kind.to_owned(), folded));
        assert_eq!(folds(true), expected.into(), "still running: {still_running}");
        let switched_off = folds(false);
        assert_eq!(switched_off.len(), kinds.len());
        assert!(switched_off.into_values().all(|folded| folded));
    }
}

#[test]
fn head_update_uses_the_publication_time_when_recorded() {
    let head = |id: i64, property: &str, sha: &str, at: i64| {
        HistoryAuditRow::builder()
            .id(id)
            .work_item_id("wrk_root")
            .property(property)
            .new_value(sha)
            .actor("engine")
            .changed_at((T0 + at).to_string())
            .basis("test")
            .build()
    };
    let history = build(
        &snapshot(vec![
            head(1, "pr_head_published", "85b42b5aaaa", 100),
            head(2, "pr_head_sha", "85b42b5aaaa111", 1000),
            head(3, "pr_head_sha", "99999999999999", 2000),
            head(4, "pr_head_published", "77777777777777", 4000),
            head(5, "pr_head_sha", "77777777777777", 3000),
        ]),
        true,
    );
    let updates: Vec<_> = history
        .events
        .iter()
        .filter(|e| e.kind == Kind::PrHeadUpdated)
        .collect();
    assert_eq!(updates[0].title, "PR head updated to 85b42b5: PR #5428");
    assert_eq!(updates[0].occurred_at_epoch_s, Some(T0 + 100));
    assert!(updates[0].detail.as_deref().unwrap().contains("published"));
    assert_eq!(updates[1].occurred_at_epoch_s, Some(T0 + 2000));
    assert!(updates[1].detail.as_deref().unwrap().contains("Boss noticed"));
    // A record made after Boss had already seen the head is not the publication.
    assert_eq!(updates[2].occurred_at_epoch_s, Some(T0 + 3000));
    assert!(updates[2].detail.as_deref().unwrap().contains("Boss noticed"));
}
/// [`ledger`] with the classification the direct-merge writer adds to a
/// failed attempt.
fn classified(rows: &[(i64, &str, &str)], classification: &str) -> Vec<HistoryAuditRow> {
    let mut ledger = ledger(rows);
    for row in ledger.iter_mut() {
        let mut payload: serde_json::Value = serde_json::from_str(row.new_value.as_deref().unwrap()).unwrap();
        if payload["event"] == "attempt_failed" {
            payload["classification"] = json!(classification);
            row.new_value = Some(payload.to_string());
        }
    }
    ledger
}

fn merge_events(rows: Vec<HistoryAuditRow>) -> Vec<WorkItemHistoryEvent> {
    build(&snapshot(rows), true)
        .events
        .into_iter()
        .filter(|e| !matches!(e.kind, Kind::WorkItemCreated | Kind::PrOpened))
        .collect()
}

/// The rows the writers record for a press while checks are still pending.
const WAITING_PRESS: [(i64, &str, &str); 5] = [
    (0, "requested", "merge_when_ready"),
    (0, "merge_attempted", "merge_when_ready"),
    (1, "accepted", "active"),
    (1, "deferred", "waiting_for_checks"),
    (1, "attempt_failed", "direct_merge_error"),
];

#[test]
fn a_waiting_press_shows_its_wait_and_no_failure() {
    for classification in ["waiting_for_checks", "mergeability_unsettled", "not_answered"] {
        let events = merge_events(classified(&WAITING_PRESS, classification));
        let titles: Vec<_> = events.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(
            titles,
            [
                "You asked to merge when ready: PR #5428",
                "Merge waiting for required checks: PR #5428",
            ],
            "{classification}"
        );
        let failed = &events[0].metadata["merge_records"][3];
        assert_eq!(failed["event"], "attempt_failed");
        assert_eq!(failed["classification"], classification);
    }
}

#[test]
fn failed_retries_of_a_standing_request_do_not_interrupt_its_wait() {
    let mut rows = WAITING_PRESS.to_vec();
    rows.extend([
        (60, "merge_attempted", "checks_passed"),
        (61, "attempt_failed", "direct_merge_error"),
        // A second press, refused before it was taken up.
        (120, "requested", "merge_when_ready"),
        (180, "merge_attempted", "checks_passed"),
        (181, "attempt_failed", "direct_merge_error"),
        (900, "merged", "merged"),
    ]);
    let titles: Vec<_> = merge_events(classified(&rows, "not_answered"))
        .into_iter()
        .map(|e| e.title)
        .collect();
    assert!(!titles.iter().any(|t| t.contains("failed")), "{titles:?}");
    assert_eq!(titles.last().unwrap(), "Pull request merged: PR #5428");
}

#[test]
fn a_failure_no_standing_request_outlives_is_shown() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (0, "merge_attempted", "merge_when_ready"),
        (1, "attempt_failed", "direct_merge_error"),
    ];
    let titles: Vec<_> = merge_events(classified(&rows, "permission"))
        .into_iter()
        .map(|e| e.title)
        .collect();
    assert_eq!(
        titles,
        [
            "You asked to merge: PR #5428",
            "Merge attempt failed (direct merge error): PR #5428",
        ]
    );
}

#[test]
fn a_press_with_nothing_after_it_is_not_a_standing_request() {
    assert_eq!(
        titles(&[(0, "requested", "merge_when_ready")]),
        ["You asked to merge: PR #5428"]
    );
}

#[test]
fn park_ids_are_not_ordered_against_audit_ids() {
    let row = |id: i64, property: &str, value: &str| {
        HistoryAuditRow::builder()
            .id(id)
            .work_item_id("wrk_root")
            .property(property)
            .new_value(value)
            .actor("engine")
            .changed_at((T0 + 100).to_string())
            .basis("test")
            .build()
    };
    let events = merge_events(vec![
        row(50, "pr_head_sha", "85b42b5aaaa111"),
        row(1, "park_schedule", r#"{"event":"woken"}"#),
    ]);
    let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
    assert_eq!(kinds, [Kind::PrHeadUpdated, Kind::ParkScheduleChanged]);
}

/// The PR's lifecycle events as (seconds after T0, title, link), oldest first.
/// Each row is (seconds after T0, audit property, basis).
fn pr_events(rows: &[(i64, &str, &str)]) -> Vec<(i64, String, String)> {
    let rows = rows
        .iter()
        .enumerate()
        .map(|(index, &(at, property, basis))| {
            let value = match property {
                "merge_intent" => json!({"event": "merged", "pr_url": PR}).to_string(),
                _ => PR.to_owned(),
            };
            HistoryAuditRow::builder()
                .id(index as i64 + 1)
                .work_item_id("wrk_root")
                .property(property)
                .new_value(value)
                .actor("engine")
                .changed_at((T0 + at).to_string())
                .basis(basis)
                .build()
        })
        .collect();
    build(&snapshot(rows), true)
        .events
        .into_iter()
        .filter(|e| e.kind != Kind::WorkItemCreated)
        .map(|e| {
            let at = e.occurred_at_epoch_s.unwrap() - T0;
            (at, e.title, e.links[0].target.clone())
        })
        .collect()
}

fn event(at: i64, title: &str) -> (i64, String, String) {
    (at, title.to_owned(), PR.to_owned())
}

/// The rows the engine writes when it opens a PR as a draft.
const DRAFTED: [(i64, &str, &str); 2] = [
    (
        10,
        boss_engine_storage_values::draft_publication::DRAFT_CREATED_PROPERTY,
        "draft_pr_created",
    ),
    (11, "pr_url", "test"),
];

#[test]
fn a_pr_still_a_draft_reads_as_drafted_not_opened() {
    assert_eq!(pr_events(&DRAFTED), [event(10, "Pull request drafted: PR #5428")]);
}

#[test]
fn a_published_draft_keeps_both_times_through_the_merge() {
    let mut rows = DRAFTED.to_vec();
    rows.push((
        900,
        boss_engine_storage_values::draft_publication::DRAFT_PUBLISHED_PROPERTY,
        boss_engine_storage_values::draft_publication::MARKED_READY_BASIS,
    ));
    rows.push((900, "merge_intent", "test"));
    assert_eq!(
        pr_events(&rows),
        [
            event(10, "Pull request drafted: PR #5428"),
            event(900, "Pull request published: PR #5428"),
            event(900, "Pull request merged: PR #5428"),
        ]
    );
}

#[test]
fn a_pr_created_ready_keeps_opened() {
    assert_eq!(
        pr_events(&[(11, "pr_url", "test")]),
        [event(11, "Pull request opened: PR #5428")]
    );
}

#[test]
fn changes_made_on_github_say_so() {
    let mut rows = DRAFTED.to_vec();
    rows.push((
        100,
        boss_engine_storage_values::draft_publication::DRAFT_PUBLISHED_PROPERTY,
        boss_engine_storage_values::draft_publication::OBSERVED_BASIS,
    ));
    rows.push((
        200,
        boss_engine_storage_values::draft_publication::DRAFT_RETURNED_PROPERTY,
        boss_engine_storage_values::draft_publication::OBSERVED_BASIS,
    ));
    assert_eq!(
        pr_events(&rows),
        [
            event(10, "Pull request drafted: PR #5428"),
            event(100, "Pull request published on GitHub: PR #5428"),
            event(200, "Pull request returned to draft on GitHub: PR #5428"),
        ]
    );
}
