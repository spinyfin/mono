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
                .basis("test")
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

fn steps(event: &WorkItemHistoryEvent) -> Vec<&str> {
    event.metadata["merge_steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

/// The sequence the repo owner reported: one press, seven History lines.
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
            "requested (merge when ready)",
            "merge attempted (direct merge)",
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
            "Removed from the merge queue (checks failed): PR #5428",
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
            "Merge request cancelled (changes requested): PR #5428",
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
            "Removed from the merge queue (failed): PR #5428",
            "Added to the merge queue: PR #5428",
            "Pull request merged: PR #5428",
        ]
    );
}

#[test]
fn a_direct_merge_reads_as_merge_now() {
    let rows = [
        (0, "requested", "merge_when_ready"),
        (0, "merge_attempted", "direct_merge"),
        (2, "enqueued", "github_accepted"),
        (5, "merged", "merged"),
    ];
    assert_eq!(
        titles(&rows),
        ["You asked to merge now: PR #5428", "Pull request merged: PR #5428"]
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
    let (implementation, implementation_run) = run("1", "chore_implementation");
    let (review, review_run) = run("2", "pr_review");
    let snapshot = WorkItemHistorySnapshot::builder()
        .requested_work_item_id("wrk_root")
        .root(root())
        .executions(vec![implementation, review])
        .runs(vec![implementation_run, review_run])
        .build();
    let folds = |plain| {
        build(&snapshot, plain)
            .events
            .into_iter()
            .filter(|e| e.kind == Kind::RunStarted)
            .map(|e| (e.id, e.metadata.contains_key("folds_into_finish")))
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    assert_eq!(
        folds(true).into_values().collect::<Vec<_>>(),
        [false, true],
        "run_1 is implementation, run_2 is review"
    );
    assert!(folds(false).into_values().all(|folded| folded));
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
}
