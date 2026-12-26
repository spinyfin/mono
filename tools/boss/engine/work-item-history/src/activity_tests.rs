use boss_engine_storage_values::work_item_history::{ActivityFeedSnapshot, HistoryAuditRow, HistoryTaskRecord};
use boss_protocol::{ActivityFeedQuery, ActivityImportance, WorkItemHistoryEventKind as Kind};
use serde_json::json;

use super::*;

const PR: &str = "https://github.com/example/repo/pull/7";

fn task(id: &str, kind: &str, parent: Option<&str>) -> HistoryTaskRecord {
    HistoryTaskRecord::builder()
        .id(id)
        .short_id(if id == "root" { 1 } else { 2 })
        .name(if id == "root" { "Root item" } else { "Revision" })
        .kind(kind)
        .status("in_review")
        .created_at("1790000000")
        .updated_at("1790000000")
        .created_via("cli")
        .maybe_parent_task_id(parent)
        .pr_url(PR)
        .product_id("prod")
        .product_name("Product")
        .product_slug("product")
        .build()
}

fn row(id: i64, item: &str, property: &str, old: Option<&str>, new: Option<&str>) -> HistoryAuditRow {
    HistoryAuditRow::builder()
        .id(id)
        .work_item_id(item)
        .property(property)
        .maybe_old_value(old)
        .maybe_new_value(new)
        .actor("engine")
        .changed_at((1_790_000_000 + id).to_string())
        .basis("test")
        .build()
}

fn operation(row: HistoryAuditRow, operation: &str) -> HistoryAuditRow {
    HistoryAuditRow {
        operation_id: Some(operation.to_owned()),
        ..row
    }
}

fn snapshot(rows: Vec<HistoryAuditRow>, tasks: Vec<HistoryTaskRecord>) -> ActivityFeedSnapshot {
    let first = rows.iter().map(|row| row.id).max();
    let last = rows.iter().map(|row| row.id).min();
    ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(tasks)
        .maybe_scan_first_id(first)
        .maybe_scan_last_id(last)
        .build()
}

fn build(snapshot: &ActivityFeedSnapshot) -> boss_protocol::ActivityFeed {
    build_activity_feed(
        snapshot,
        &ActivityFeedQuery {
            limit: 100,
            ..Default::default()
        },
    )
}

fn kinds(feed: &boss_protocol::ActivityFeed) -> Vec<Kind> {
    feed.events.iter().map(|event| event.event.kind).collect()
}

#[test]
fn retries_do_not_make_resumed_but_a_real_stop_does() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "status", Some("todo"), Some("active")),
        HistoryAuditRow {
            basis: "demote_active_work_item_to_todo".into(),
            ..row(3, "root", "status", Some("active"), Some("todo"))
        },
        row(4, "root", "status", Some("todo"), Some("active")),
        row(5, "root", "status", Some("active"), Some("blocked")),
        HistoryAuditRow {
            actor: "human".into(),
            ..row(6, "root", "status", Some("blocked"), Some("active"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    assert_eq!(
        kinds(&feed),
        vec![Kind::WorkItemResumed, Kind::WorkItemStarted, Kind::WorkItemCreated]
    );
    assert_eq!(feed.events[0].event.title, "Resumed work");
    assert_eq!(feed.events[1].event.title, "Started work");
    assert_eq!(feed.events[2].event.title, "Work item created from the command line");
}

#[test]
fn repeated_failures_collapse_until_real_progress() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        operation(row(2, "root", "status", Some("active"), Some("blocked")), "op1"),
        operation(
            row(
                3,
                "root",
                "blocked_reason",
                Some("worker_failed"),
                Some("worker_failed"),
            ),
            "op1",
        ),
        operation(
            row(
                4,
                "root",
                "blocked_reason",
                Some("worker_failed"),
                Some("worker_failed"),
            ),
            "op2",
        ),
        row(5, "root", "dispatch_failed_reason", None, Some("no_eligible_host")),
        row(6, "root", "pr_url", None, Some(PR)),
        operation(row(7, "root", "status", Some("active"), Some("blocked")), "op3"),
        operation(row(8, "root", "blocked_reason", None, Some("worker_failed")), "op3"),
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let failures: Vec<_> = feed
        .events
        .iter()
        .filter(|event| event.event.kind == Kind::WorkItemFailed)
        .collect();
    assert_eq!(failures.len(), 2);
    assert_eq!(failures[0].ledger_id, 7);
    assert_eq!(failures[1].ledger_id, 2);
    assert_eq!(failures[0].event.title, "Work failed");
}

#[test]
fn review_and_question_events_are_one_per_batch_with_revision_link() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        HistoryAuditRow {
            property: "review_batch".into(),
            new_value: Some("started".into()),
            detail: Some(json!({"batch_id":"batch"}).to_string()),
            ..row(2, "root", "review_batch", None, Some("started"))
        },
        HistoryAuditRow {
            property: "review_batch".into(),
            new_value: Some("completed".into()),
            detail: Some(json!({"batch_id":"batch","findings_count":3,"revision_task_id":"rev"}).to_string()),
            ..row(3, "root", "review_batch", None, Some("completed"))
        },
        HistoryAuditRow {
            property: "owner_question".into(),
            detail: Some(json!({"question_id":"q"}).to_string()),
            ..row(4, "root", "owner_question", None, Some("needed"))
        },
        HistoryAuditRow {
            property: "owner_question".into(),
            detail: Some(json!({"question_id":"q"}).to_string()),
            ..row(5, "root", "owner_question", None, Some("answered"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root, task("rev", "revision", Some("root"))]));
    let review = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::ReviewCompleted)
        .unwrap();
    assert_eq!(review.event.title, "Review completed: 3 findings, revision created");
    assert!(
        review
            .event
            .links
            .iter()
            .any(|link| { link.kind == boss_protocol::WorkItemHistoryLinkKind::WorkItem && link.target == "rev" })
    );
    let needed = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::AttentionRaised)
        .unwrap();
    assert_eq!(needed.importance, ActivityImportance::Key);
    assert_eq!(needed.event.title, "Needs your answer");
}

#[test]
fn revisions_are_not_separate_items_and_cleanup_is_quiet() {
    let root = task("root", "chore", None);
    let rev = task("rev", "revision", Some("root"));
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "rev", "status", None, Some("todo")),
        row(3, "rev", "status", Some("todo"), Some("active")),
        row(4, "rev", "status", Some("active"), Some("archived")),
        row(5, "rev", "deleted_at", None, Some("1790000100")),
    ];
    let feed = build(&snapshot(rows, vec![root, rev]));
    assert_eq!(kinds(&feed), vec![Kind::WorkItemCreated]);
    assert_eq!(feed.events[0].event.work_item_id, "root");
}

#[test]
fn merge_rows_collapse_to_set_cancelled_and_one_merged() {
    let root = task("root", "chore", None);
    let accepted = |id| HistoryAuditRow {
        reason_code: Some("active".into()),
        ..row(
            id,
            "root",
            "merge_intent",
            None,
            Some(&json!({"event":"accepted","intent_id":"mi","pr_url":PR}).to_string()),
        )
    };
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        accepted(2),
        HistoryAuditRow {
            reason_code: Some("new_request".into()),
            ..row(
                3,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"cleared","intent_id":"mi","pr_url":PR}).to_string()),
            )
        },
        accepted(4),
        HistoryAuditRow {
            reason_code: Some("task_deleted".into()),
            ..row(
                5,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"cleared","intent_id":"mi2","pr_url":PR}).to_string()),
            )
        },
        HistoryAuditRow {
            reason_code: Some("merged".into()),
            ..row(
                6,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"merged","intent_id":"mi2","pr_url":PR}).to_string()),
            )
        },
        HistoryAuditRow {
            reason_code: Some("merged".into()),
            basis: "github_merge_intents.status".into(),
            ..row(
                7,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"merged","intent_id":"gh","pr_url":PR}).to_string()),
            )
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let merge: Vec<_> = feed
        .events
        .iter()
        .filter(|event| {
            matches!(
                event.event.kind,
                Kind::MergeRequested | Kind::MergeCancelled | Kind::PrMerged
            )
        })
        .collect();
    assert_eq!(merge.len(), 3, "{:?}", kinds(&feed));
    assert_eq!(merge[0].event.kind, Kind::PrMerged);
    assert_eq!(merge[0].ledger_id, 6);
    assert_eq!(merge[1].event.kind, Kind::MergeCancelled);
    assert!(merge[1].event.title.contains("the task was deleted"));
    assert_eq!(merge[2].event.kind, Kind::MergeRequested);
}

#[test]
fn merged_falls_back_to_status_for_items_already_done_or_human_driven() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        HistoryAuditRow {
            basis: "mark_chore_pr_merged".into(),
            ..row(2, "root", "status", Some("in_review"), Some("done"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    assert_eq!(kinds(&feed), vec![Kind::PrMerged, Kind::WorkItemCreated]);
    assert_eq!(feed.events[0].importance, ActivityImportance::Key);
}

#[test]
fn deleted_and_archived_carry_actor_and_reason() {
    let mut root = task("root", "chore", None);
    root.archived_reason = Some("duplicate".into());
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        HistoryAuditRow {
            actor: "human".into(),
            ..row(2, "root", "status", Some("done"), Some("archived"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            ..row(3, "root", "deleted_at", None, Some("1790000100"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let archived = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemArchived)
        .unwrap();
    assert_eq!(archived.event.actor.as_deref(), Some("human"));
    assert_eq!(archived.event.detail.as_deref(), Some("duplicate"));
    assert!(
        feed.events
            .iter()
            .any(|event| event.event.kind == Kind::WorkItemDeleted)
    );
}

#[test]
fn limits_keep_the_next_cursor_inside_the_scanned_window() {
    let root = task("root", "chore", None);
    let mut rows = vec![row(1, "root", "status", None, Some("todo"))];
    for id in 2..8 {
        rows.push(row(id, "root", "pr_url", None, Some(PR)));
    }
    let snapshot = ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![root])
        .scan_first_id(7)
        .scan_last_id(1)
        .next_cursor(1)
        .build();
    let feed = build_activity_feed(
        &snapshot,
        &ActivityFeedQuery {
            limit: 2,
            ..Default::default()
        },
    );
    assert_eq!(feed.events.len(), 2);
    assert_eq!(feed.next_cursor.as_ref().unwrap().seq, 6);
    let older = ActivityFeedSnapshot::builder()
        .context_rows(vec![row(1, "root", "status", None, Some("todo"))])
        .tasks(vec![task("root", "chore", None)])
        .scan_first_id(1)
        .scan_last_id(1)
        .build();
    let sparse = build_activity_feed(&older, &ActivityFeedQuery::default());
    assert!(sparse.next_cursor.is_none());
}

#[test]
fn sparse_pages_still_return_a_cursor() {
    let root = task("root", "chore", None);
    let snapshot = ActivityFeedSnapshot::builder()
        .context_rows(vec![row(1, "root", "status", None, Some("todo"))])
        .tasks(vec![root])
        .scan_first_id(900)
        .scan_last_id(801)
        .next_cursor(801)
        .build();
    let feed = build_activity_feed(
        &snapshot,
        &ActivityFeedQuery {
            kinds: vec![Kind::PrMerged],
            limit: 50,
            ..Default::default()
        },
    );
    assert!(feed.events.is_empty());
    assert_eq!(feed.next_cursor.unwrap().seq, 801);
}

#[test]
fn common_events_agree_with_per_item_history() {
    let root = task("root", "chore", None);
    let snapshot = WorkItemHistorySnapshot::builder()
        .requested_work_item_id("root")
        .root(root.clone())
        .audit_rows(vec![
            row(1, "root", "pr_url", None, Some(PR)),
            row(
                2,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"merged","intent_id":"mi","pr_url":PR}).to_string()),
            ),
        ])
        .build();
    let history = build_work_item_history(&snapshot, false, 1_790_001_000);
    let activity = build(&snapshot_for_agreement(root, snapshot.audit_rows.clone()));
    for kind in [Kind::PrOpened, Kind::PrMerged] {
        let from_history = history.events.iter().find(|event| event.kind == kind).unwrap();
        let from_activity = activity.events.iter().find(|event| event.event.kind == kind).unwrap();
        assert_eq!(from_activity.event.title, from_history.title);
        for link in &from_history.links {
            assert!(
                from_activity.event.links.contains(link),
                "activity links {:?} must contain {link:?}",
                from_activity.event.links
            );
        }
    }
}

fn snapshot_for_agreement(root: HistoryTaskRecord, rows: Vec<HistoryAuditRow>) -> ActivityFeedSnapshot {
    let first = rows.iter().map(|row| row.id).max();
    let last = rows.iter().map(|row| row.id).min();
    ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![root])
        .maybe_scan_first_id(first)
        .maybe_scan_last_id(last)
        .build()
}

/// Measurement for the "do retries flip status?" question: a dispatch retry
/// bounces `active -> todo -> active`, so every retry writes two status rows.
/// The feed must treat those as churn, not as stops and resumptions.
#[test]
fn fifty_retry_cycles_flip_status_one_hundred_times_without_resumed_events() {
    let root = task("root", "chore", None);
    let mut rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "status", Some("todo"), Some("active")),
    ];
    let mut id = 3;
    for _ in 0..50 {
        rows.push(HistoryAuditRow {
            basis: "demote_active_work_item_to_todo".into(),
            ..row(id, "root", "status", Some("active"), Some("todo"))
        });
        id += 1;
        rows.push(HistoryAuditRow {
            basis: "start_execution_run_on_host_with_tmux_hosting".into(),
            ..row(id, "root", "status", Some("todo"), Some("active"))
        });
        id += 1;
    }
    let flips = rows
        .iter()
        .filter(|row| row.property == "status" && row.old_value.is_some())
        .count();
    assert_eq!(flips, 101, "one real start plus 50 two-row retry cycles");
    let feed = build(&snapshot(rows, vec![root]));
    assert_eq!(
        feed.events
            .iter()
            .filter(|event| event.event.kind == Kind::WorkItemStarted)
            .count(),
        1
    );
    assert_eq!(
        feed.events
            .iter()
            .filter(|event| event.event.kind == Kind::WorkItemResumed)
            .count(),
        0,
        "retry churn must not produce Resumed events"
    );
}

#[test]
fn deliberate_parks_are_not_failures_and_filters_apply() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "dispatch_failed_reason", None, Some("deliberate_park")),
    ];
    let feed = build(&snapshot(rows, vec![root.clone()]));
    assert!(feed.events.iter().all(|event| event.event.kind != Kind::WorkItemFailed));

    let key_only = build_activity_feed(
        &snapshot(vec![row(1, "root", "status", None, Some("todo"))], vec![root]),
        &ActivityFeedQuery {
            importance: Some(ActivityImportance::Key),
            ..Default::default()
        },
    );
    assert!(key_only.events.is_empty());
}
