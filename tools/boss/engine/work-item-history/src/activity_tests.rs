use std::collections::HashSet;

use boss_engine_storage_values::work_item_history::{
    ActivityFeedSnapshot, HistoryAuditRow, HistoryOperatorQuestionRecord, HistoryTaskRecord,
    SCOPE_GATE_CHOICE_FOLLOW_UP, SCOPE_GATE_CHOICE_IN_SCOPE, SCOPE_GATE_CHOICE_OUT_OF_SCOPE, START_EXECUTION_RUN_BASIS,
};
use boss_protocol::{ActivityCategory, ActivityFeedQuery, ActivityImportance, WorkItemHistoryEventKind as Kind};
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
        HistoryAuditRow {
            basis: START_EXECUTION_RUN_BASIS.into(),
            ..row(2, "root", "status", Some("todo"), Some("active"))
        },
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
        // Engine moves blocked -> todo -> active (two rows): still a real stop.
        row(7, "root", "status", Some("active"), Some("blocked")),
        row(8, "root", "status", Some("blocked"), Some("todo")),
        HistoryAuditRow {
            basis: START_EXECUTION_RUN_BASIS.into(),
            ..row(9, "root", "status", Some("todo"), Some("active"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    assert_eq!(
        kinds(&feed),
        vec![
            Kind::WorkItemResumed,
            Kind::WorkItemResumed,
            Kind::WorkItemStarted,
            Kind::WorkItemCreated
        ]
    );
    assert_eq!(feed.events[0].ledger_id, 9);
    assert_eq!(feed.events[0].event.title, "Resumed work");
    assert_eq!(feed.events[1].ledger_id, 6);
    assert_eq!(feed.events[1].event.title, "Someone resumed work on a task");
    assert_eq!(feed.events[2].event.title, "Started work");
    assert_eq!(feed.events[3].event.title, "Work item created from the command line");
}

#[test]
fn archived_to_active_emits_only_restored_with_unique_ids_across_pages() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "status", Some("todo"), Some("archived")),
        row(3, "root", "status", Some("archived"), Some("active")),
    ];
    let snap = snapshot(rows, vec![root]);
    let full = build(&snap);
    let ids: HashSet<_> = full.events.iter().map(|e| e.event.id.clone()).collect();
    assert_eq!(ids.len(), full.events.len(), "duplicate ids in {:?}", full.events);
    let at_3: Vec<_> = full.events.iter().filter(|e| e.ledger_id == 3).collect();
    assert_eq!(at_3.len(), 1);
    assert_eq!(at_3[0].event.kind, Kind::WorkItemRestored);

    let page1 = build_activity_feed(
        &snap,
        &ActivityFeedQuery {
            limit: 1,
            ..Default::default()
        },
    );
    assert_eq!(page1.events.len(), 1);
    assert_eq!(page1.events[0].event.id, "audit:3");
    assert_eq!(page1.events[0].event.kind, Kind::WorkItemRestored);
    assert_eq!(page1.next_cursor.as_ref().unwrap().seq, 3);
}

#[test]
fn repeated_failures_collapse_until_real_progress_or_real_restart() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "status", Some("todo"), Some("active")),
        row(3, "root", "dispatch_failed_reason", None, Some("no_eligible_host")),
        // Automatic retry (active -> todo -> active) does not reset the failure anchor.
        row(4, "root", "status", Some("active"), Some("todo")),
        row(5, "root", "status", Some("todo"), Some("active")),
        row(6, "root", "dispatch_failed_reason", None, Some("no_eligible_host")),
        // Clearing or replacing a PR URL does not count as progress.
        row(7, "root", "pr_url", Some(PR), None),
        row(
            8,
            "root",
            "pr_url",
            Some(PR),
            Some("https://github.com/example/repo/pull/8"),
        ),
        row(9, "root", "dispatch_failed_reason", None, Some("no_eligible_host")),
        // Real restart via blocked -> todo -> active resets the failure anchor.
        row(10, "root", "status", Some("active"), Some("blocked")),
        row(11, "root", "status", Some("blocked"), Some("todo")),
        row(12, "root", "status", Some("todo"), Some("active")),
        operation(row(13, "root", "status", Some("active"), Some("blocked")), "op3"),
        operation(row(14, "root", "blocked_reason", None, Some("worker_failed")), "op3"),
        // Binding an empty PR URL counts as progress and resets the anchor.
        row(15, "root", "pr_url", None, Some(PR)),
        operation(row(16, "root", "status", Some("active"), Some("blocked")), "op4"),
        operation(row(17, "root", "blocked_reason", None, Some("worker_failed")), "op4"),
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let failures: Vec<_> = feed
        .events
        .iter()
        .filter(|event| event.event.kind == Kind::WorkItemFailed)
        .collect();
    assert_eq!(
        failures.iter().map(|e| e.ledger_id).collect::<Vec<_>>(),
        vec![16, 13, 3]
    );
    assert_eq!(failures[0].event.title, "Work failed");
}

#[test]
fn guide_and_review_start_failures_are_not_item_failed_events() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "status", Some("todo"), Some("in_review")),
        HistoryAuditRow {
            basis: boss_engine_storage_values::work_item_history::GUIDE_DISPATCH_FAILED_BASIS.into(),
            ..row(3, "root", "dispatch_failed_reason", None, Some("no_eligible_host"))
        },
        HistoryAuditRow {
            basis: boss_engine_storage_values::work_item_history::PR_REVIEW_DISPATCH_FAILED_BASIS.into(),
            ..row(4, "root", "dispatch_failed_reason", None, Some("no_eligible_host"))
        },
        operation(row(5, "root", "status", Some("todo"), Some("in_review")), "rev_op"),
        operation(
            row(6, "root", "dispatch_failed_reason", None, Some("no_eligible_host")),
            "rev_op",
        ),
    ];
    let feed = build(&snapshot(rows, vec![root]));
    assert!(
        feed.events.iter().all(|event| event.event.kind != Kind::WorkItemFailed),
        "unexpected failure events: {:?}",
        feed.events
    );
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
fn closed_owner_question_does_not_emit_a_second_needs_your_answer() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        HistoryAuditRow {
            property: "owner_question".into(),
            detail: Some(json!({"question_id":"q"}).to_string()),
            ..row(2, "root", "owner_question", None, Some("needed"))
        },
        HistoryAuditRow {
            property: "owner_question".into(),
            detail: Some(json!({"question_id":"q","status":"withdrawn"}).to_string()),
            ..row(3, "root", "owner_question", None, Some("closed"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let questions: Vec<_> = feed
        .events
        .iter()
        .filter(|event| event.event.title == "Needs your answer")
        .collect();
    assert_eq!(questions.len(), 1, "{:?}", kinds(&feed));
    assert_eq!(questions[0].ledger_id, 2);
    assert!(
        feed.events
            .iter()
            .all(|event| event.event.kind != Kind::AttentionRaised || event.ledger_id == 2)
    );
}

#[test]
fn failed_review_batch_is_ranked_key() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        HistoryAuditRow {
            property: "review_batch".into(),
            new_value: Some("failed".into()),
            detail: Some(json!({"batch_id":"batch"}).to_string()),
            ..row(2, "root", "review_batch", None, Some("failed"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let failed = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::ReviewCompleted)
        .unwrap();
    assert_eq!(failed.importance, ActivityImportance::Key);
    assert_eq!(failed.event.title, "Review failed");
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
        row(6, "rev", "blocked_reason", None, Some("worker_failed")),
    ];
    let feed = build(&snapshot(rows, vec![root, rev]));
    assert_eq!(kinds(&feed), vec![Kind::WorkItemFailed, Kind::WorkItemCreated]);
    let failed = &feed.events[0];
    assert_eq!(failed.event.work_item_id, "root");
    assert_eq!(failed.event.title, "Revision failed");
    assert!(
        failed
            .event
            .links
            .iter()
            .any(|link| link.kind == boss_protocol::WorkItemHistoryLinkKind::WorkItem && link.target == "rev")
    );
    assert_eq!(feed.events[1].event.work_item_id, "root");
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
    assert!(
        merge[1].event.title.contains("the task was deleted"),
        "{}",
        merge[1].event.title
    );
    assert_eq!(merge[2].event.kind, Kind::MergeRequested);
}

#[test]
fn dequeue_rows_deduplicate_per_request_preferring_specific_reason() {
    let root = task("root", "chore", None);
    let dequeued = |id, reason: &str, head: &str| HistoryAuditRow {
        reason_code: Some(reason.into()),
        ..row(
            id,
            "root",
            "merge_intent",
            None,
            Some(&json!({"event":"dequeued","pr_url":PR,"head_sha":head}).to_string()),
        )
    };
    let accepted = |id, intent: &str| HistoryAuditRow {
        reason_code: Some("active".into()),
        ..row(
            id,
            "root",
            "merge_intent",
            None,
            Some(&json!({"event":"accepted","intent_id":intent,"pr_url":PR}).to_string()),
        )
    };
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        accepted(2, "mi1"),
        // Generic trigger lands first, specific trigger lands second.
        dequeued(3, "dequeued", "abc"),
        dequeued(4, "failed_checks", "abc"),
        // New accepted request resets dedup so a later removal at the same head appears.
        accepted(5, "mi2"),
        dequeued(6, "failed_checks", "abc"),
        dequeued(7, "dequeued", "abc"),
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let removals: Vec<_> = feed
        .events
        .iter()
        .filter(|e| e.event.title.starts_with("Removed from the merge queue"))
        .collect();
    assert_eq!(removals.len(), 2, "expected one removal per request: {:?}", removals);
    // The oldest row keeps the event's identity; the later row sharpens the reason.
    assert_eq!(removals[1].ledger_id, 3);
    for removal in &removals {
        assert_eq!(removal.event.kind, Kind::MergeDequeued);
        assert!(
            removal.event.title.contains("required checks failed"),
            "expected specific reason, got: {}",
            removal.event.title
        );
    }
}

#[test]
fn merged_falls_back_to_status_row_when_no_merge_intent_exists() {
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
fn already_done_and_human_driven_items_emit_one_merged_from_merge_intent() {
    for status in ["done", "in_review"] {
        let mut root = task("root", "chore", None);
        root.status = status.into();
        let rows = vec![
            row(1, "root", "status", None, Some("todo")),
            HistoryAuditRow {
                reason_code: Some("merged".into()),
                ..row(
                    2,
                    "root",
                    "merge_intent",
                    None,
                    Some(&json!({"event":"merged","intent_id":"mi","pr_url":PR}).to_string()),
                )
            },
        ];
        let feed = build(&snapshot(rows, vec![root]));
        let merged: Vec<_> = feed.events.iter().filter(|e| e.event.kind == Kind::PrMerged).collect();
        assert_eq!(merged.len(), 1, "status={status}");
        assert_eq!(merged[0].importance, ActivityImportance::Key);
    }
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
            basis: "manual_status_change".into(),
            ..row(3, "root", "status", Some("archived"), Some("todo"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            ..row(4, "root", "status", Some("todo"), Some("archived"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            basis: "task_deleted peer=mac_app".into(),
            reason_code: Some("task_deleted".into()),
            ..row(5, "root", "deleted_at", None, Some("1790000100"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            basis: "restore_task peer=mac_app".into(),
            reason_code: Some("restore_task".into()),
            ..row(6, "root", "deleted_at", Some("1790000100"), None)
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    let archives: Vec<_> = feed
        .events
        .iter()
        .filter(|event| event.event.kind == Kind::WorkItemArchived)
        .collect();
    assert_eq!(archives.len(), 2);
    assert_eq!(archives[0].ledger_id, 4);
    assert_eq!(archives[0].event.detail.as_deref(), Some("duplicate"));
    assert_eq!(archives[1].ledger_id, 2);
    assert_eq!(
        archives[1].event.detail, None,
        "older archive must not inherit latest reason"
    );
    let deleted = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemDeleted)
        .unwrap();
    assert_eq!(deleted.event.actor.as_deref(), Some("human"));
    assert_eq!(deleted.event.detail.as_deref(), Some("Deleted by you"));
    let restored = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemRestored && event.ledger_id == 6)
        .unwrap();
    assert_eq!(restored.event.detail.as_deref(), Some("Restored by you"));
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
    let mut root = task("root", "chore", None);
    root.source_automation_id = Some("auto_1".into());
    root.source_automation_name = Some("Nightly".into());
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "pr_url", None, Some(PR)),
        row(
            3,
            "root",
            "merge_intent",
            None,
            Some(&json!({"event":"merged","intent_id":"mi","pr_url":PR}).to_string()),
        ),
        HistoryAuditRow {
            actor: "human".into(),
            ..row(4, "root", "status", Some("done"), Some("archived"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            basis: "task_deleted peer=mac_app".into(),
            reason_code: Some("task_deleted".into()),
            ..row(5, "root", "deleted_at", None, Some("1790000100"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            basis: "restore_task peer=mac_app".into(),
            reason_code: Some("restore_task".into()),
            ..row(6, "root", "deleted_at", Some("1790000100"), None)
        },
    ];
    let snapshot = WorkItemHistorySnapshot::builder()
        .requested_work_item_id("root")
        .root(root.clone())
        .source_automation_name("Nightly")
        .audit_rows(rows.clone())
        .build();
    let history = build_work_item_history(&snapshot, false, 1_790_001_000);
    let activity = build(&snapshot_for_agreement(root.clone(), rows));
    for kind in [
        Kind::WorkItemCreated,
        Kind::PrOpened,
        Kind::PrMerged,
        Kind::WorkItemArchived,
        Kind::WorkItemDeleted,
        Kind::WorkItemRestored,
    ] {
        let from_history = history
            .events
            .iter()
            .find(|event| event.kind == kind)
            .unwrap_or_else(|| panic!("missing {kind:?} in history"));
        let from_activity = activity
            .events
            .iter()
            .find(|event| event.event.kind == kind)
            .unwrap_or_else(|| panic!("missing {kind:?} in activity"));
        assert_eq!(
            from_activity.event.title, from_history.title,
            "title mismatch for {kind:?}"
        );
        assert_eq!(
            from_activity.event.detail, from_history.detail,
            "detail mismatch for {kind:?}"
        );
        for link in &from_history.links {
            assert!(
                from_activity.event.links.contains(link),
                "activity links {:?} must contain {link:?}",
                from_activity.event.links
            );
        }
    }
}

/// Merge events take the per-item history's default (plain timeline) path, so
/// the feed and the history must word and classify them identically.
#[test]
fn merge_events_agree_with_plain_per_item_history() {
    let root = task("root", "chore", None);
    let merge_row = |id, reason: &str, payload: Value| HistoryAuditRow {
        reason_code: Some(reason.into()),
        ..row(id, "root", "merge_intent", None, Some(&payload.to_string()))
    };
    let rows = vec![
        merge_row(10, "active", json!({"event":"accepted","intent_id":"a","pr_url":PR})),
        merge_row(
            11,
            "moved_out_of_review",
            json!({"event":"cleared","intent_id":"a","pr_url":PR}),
        ),
        merge_row(12, "dequeued", json!({"event":"dequeued","pr_url":PR,"head_sha":"h1"})),
        merge_row(
            13,
            "failed_checks",
            json!({"event":"dequeued","pr_url":PR,"head_sha":"h1"}),
        ),
    ];
    let snapshot = WorkItemHistorySnapshot::builder()
        .requested_work_item_id("root")
        .root(root.clone())
        .audit_rows(rows.clone())
        .build();
    let history = build_work_item_history(&snapshot, false, 1_790_001_000);
    let activity = build(&snapshot_for_agreement(root, rows));
    let merge_kinds = [Kind::MergeRequested, Kind::MergeCancelled, Kind::MergeDequeued];
    let feed_events: Vec<_> = activity
        .events
        .iter()
        .filter(|event| merge_kinds.contains(&event.event.kind))
        .collect();
    assert_eq!(feed_events.len(), 3, "{:?}", kinds(&activity));
    for from_activity in feed_events {
        let from_history = history
            .events
            .iter()
            .find(|event| event.id == from_activity.event.id)
            .unwrap_or_else(|| panic!("history is missing {}", from_activity.event.id));
        assert_eq!(from_activity.event.kind, from_history.kind);
        assert_eq!(from_activity.event.title, from_history.title);
        assert_eq!(from_activity.event.detail, from_history.detail);
    }
}

#[test]
fn activity_only_event_kinds_always_carry_normalized_times() {
    let root = task("root", "chore", None);
    let rows = vec![
        row(1, "root", "status", None, Some("todo")),
        row(2, "root", "status", Some("todo"), Some("active")),
        row(3, "root", "status", Some("active"), Some("blocked")),
        operation(row(4, "root", "blocked_reason", None, Some("worker_failed")), "op1"),
        row(5, "root", "status", Some("blocked"), Some("active")),
        HistoryAuditRow {
            property: "review_batch".into(),
            ..row(6, "root", "review_batch", None, Some("started"))
        },
        HistoryAuditRow {
            reason_code: Some("task_deleted".into()),
            ..row(
                7,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"cleared","intent_id":"a","pr_url":PR}).to_string()),
            )
        },
        HistoryAuditRow {
            reason_code: Some("failed_checks".into()),
            ..row(
                8,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event":"dequeued","pr_url":PR,"head_sha":"h1"}).to_string()),
            )
        },
        HistoryAuditRow {
            reason_code: Some("task_deleted".into()),
            ..row(9, "root", "deleted_at", None, Some("1790000100"))
        },
    ];
    let feed = build(&snapshot(rows, vec![root]));
    for kind in [
        Kind::MergeCancelled,
        Kind::MergeDequeued,
        Kind::ReviewStarted,
        Kind::WorkItemDeleted,
        Kind::WorkItemFailed,
        Kind::WorkItemResumed,
        Kind::WorkItemStarted,
    ] {
        let ev = feed
            .events
            .iter()
            .find(|e| e.event.kind == kind)
            .unwrap_or_else(|| panic!("missing {kind:?} in {:?}", kinds(&feed)));
        assert!(ev.event.occurred_at_epoch_s.is_some(), "{kind:?} lacks epoch time");
        assert!(ev.event.occurred_at_rfc3339.is_some(), "{kind:?} lacks rfc3339 time");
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

#[test]
fn accepted_requests_survive_real_github_and_trunk_write_order() {
    for (path, names) in [
        (
            "github",
            vec!["requested", "merge_attempted", "enqueued", "accepted", "merged"],
        ),
        (
            "trunk",
            vec![
                "requested",
                "merge_attempted",
                "attempt_recorded",
                "enqueued",
                "accepted",
                "merged",
            ],
        ),
        ("queue first", vec!["enqueued", "accepted", "merged"]),
        (
            "attempt first",
            vec!["merge_attempted", "enqueued", "accepted", "merged"],
        ),
    ] {
        let rows: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| {
                row(
                    index as i64 + 10,
                    "root",
                    "merge_intent",
                    None,
                    Some(&json!({"event": name, "pr_url": PR}).to_string()),
                )
            })
            .collect();
        let root = task("root", "chore", None);
        let history = build_work_item_history(
            &WorkItemHistorySnapshot::builder()
                .requested_work_item_id("root")
                .root(root.clone())
                .audit_rows(rows.clone())
                .build(),
            false,
            1_790_001_000,
        );
        let feed = build(&snapshot(rows, vec![root]));
        let requests: Vec<_> = feed
            .events
            .iter()
            .filter(|e| e.event.kind == Kind::MergeRequested)
            .collect();
        assert_eq!(requests.len(), 1, "{path}: {:?}", kinds(&feed));
        assert_eq!(
            requests[0].ledger_id, 10,
            "{path}: the first request fact keeps its identity"
        );
        assert_eq!(
            feed.events.iter().filter(|e| e.event.kind == Kind::PrMerged).count(),
            1,
            "{path}"
        );
        assert_eq!(
            history.events.iter().filter(|e| e.kind == Kind::MergeQueued).count(),
            1,
            "{path}: timeline keeps its queue entry"
        );
        let queue = history.events.iter().find(|e| e.kind == Kind::MergeQueued).unwrap();
        assert!(
            queue.metadata["merge_records"]
                .as_array()
                .unwrap()
                .iter()
                .any(|record| record["event"] == "accepted"),
            "{path}: acceptance stays grouped with queue entry"
        );
    }
}

#[test]
fn queue_first_request_stays_visible_after_removal_and_cancellation() {
    let rows = ["enqueued", "accepted", "dequeued", "cleared"]
        .iter()
        .enumerate()
        .map(|(i, event)| {
            row(
                i as i64 + 10,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event": event, "pr_url": PR}).to_string()),
            )
        })
        .collect();
    let feed = build(&snapshot(rows, vec![task("root", "chore", None)]));
    assert_eq!(
        feed.events
            .iter()
            .filter(|e| e.event.kind == Kind::MergeRequested)
            .count(),
        1
    );
    assert!(feed.events.iter().any(|e| e.event.kind == Kind::MergeCancelled));
    assert!(feed.events.iter().any(|e| e.event.kind == Kind::MergeDequeued));
}

#[test]
fn filtering_the_feed_by_merge_cancelled_and_merge_dequeued_returns_those_events() {
    let rows = ["accepted", "dequeued", "cleared"]
        .iter()
        .enumerate()
        .map(|(i, event)| {
            row(
                i as i64 + 10,
                "root",
                "merge_intent",
                None,
                Some(&json!({"event": event, "pr_url": PR}).to_string()),
            )
        })
        .collect();
    let snapshot = snapshot(rows, vec![task("root", "chore", None)]);
    let cancelled = build_activity_feed(
        &snapshot,
        &ActivityFeedQuery {
            kinds: vec![Kind::MergeCancelled],
            limit: 100,
            ..Default::default()
        },
    );
    assert_eq!(cancelled.events.len(), 1, "{:?}", kinds(&cancelled));
    assert_eq!(cancelled.events[0].event.kind, Kind::MergeCancelled);
    let dequeued = build_activity_feed(
        &snapshot,
        &ActivityFeedQuery {
            kinds: vec![Kind::MergeDequeued],
            limit: 100,
            ..Default::default()
        },
    );
    assert_eq!(dequeued.events.len(), 1, "{:?}", kinds(&dequeued));
    assert_eq!(dequeued.events[0].event.kind, Kind::MergeDequeued);

    let merge = build_activity_feed(
        &snapshot,
        &ActivityFeedQuery {
            categories: vec![ActivityCategory::Merge],
            limit: 100,
            ..Default::default()
        },
    );
    assert!(
        merge.events.iter().all(|event| {
            matches!(
                event.event.kind,
                Kind::MergeCancelled | Kind::MergeDequeued | Kind::MergeRequested | Kind::PrMerged
            )
        }),
        "{:?}",
        kinds(&merge)
    );
    assert!(
        merge
            .events
            .iter()
            .any(|event| event.event.kind == Kind::MergeCancelled)
    );
}

#[test]
fn merge_endings_use_plain_reasons_in_both_surfaces() {
    for (reason, phrase) in [
        ("", ""),
        ("dequeued", ""),
        ("pr_rebound", "the pull request changed"),
        ("non_remediation_revision", "a revision replaced the request"),
        ("failed_checks", "required checks failed"),
        ("test_failure", "required checks failed"),
        ("head_conflict", "the pull request has merge conflicts"),
        ("base_branch_mismatch", "the target branch changed"),
    ] {
        for (ending, title) in [
            ("dequeued", "Removed from the merge queue"),
            ("cleared", "Merge request cancelled"),
        ] {
            let rows = vec![
                row(
                    10,
                    "root",
                    "merge_intent",
                    None,
                    Some(&json!({"event":"accepted","pr_url":PR}).to_string()),
                ),
                HistoryAuditRow {
                    reason_code: Some(reason.into()),
                    ..row(
                        11,
                        "root",
                        "merge_intent",
                        None,
                        Some(&json!({"event":ending,"pr_url":PR}).to_string()),
                    )
                },
            ];
            let root = task("root", "chore", None);
            let history = build_work_item_history(
                &WorkItemHistorySnapshot::builder()
                    .requested_work_item_id("root")
                    .root(root.clone())
                    .audit_rows(rows.clone())
                    .build(),
                false,
                1_790_001_000,
            );
            let feed = build(&snapshot(rows, vec![root]));
            let expected = if ending == "cleared" {
                crate::merge_intent_title("cleared", Some("PR #7"), reason, Some("engine"), Some("test"))
            } else if phrase.is_empty() {
                format!("{title}: PR #7")
            } else {
                format!("{title} ({phrase}): PR #7")
            };
            assert_eq!(
                feed.events.iter().find(|e| e.ledger_id == 11).unwrap().event.title,
                expected
            );
            assert_eq!(
                history.events.iter().find(|e| e.id == "audit:11").unwrap().title,
                expected
            );
        }
    }
}

fn question_card(id: &str, created_via: &str, pr_number: i64) -> HistoryTaskRecord {
    HistoryTaskRecord::builder()
        .id(id)
        .short_id(10)
        .name("Scope decision for PR #5850: tidy the parser")
        .kind("chore")
        .status("archived")
        .created_at("1790000000")
        .updated_at("1790000000")
        .created_via(created_via)
        .origin_pr_number(pr_number)
        .product_id("prod")
        .product_name("Product")
        .product_slug("product")
        .build()
}

fn owner_task(id: &str, name: &str, pr_url: &str) -> HistoryTaskRecord {
    HistoryTaskRecord::builder()
        .id(id)
        .short_id(5850)
        .name(name)
        .kind("chore")
        .status("in_review")
        .created_at("1790000000")
        .updated_at("1790000000")
        .created_via("cli")
        .pr_url(pr_url)
        .product_id("prod")
        .product_name("Product")
        .product_slug("product")
        .build()
}

fn scope_question_json(findings: usize, pr_url: &str) -> String {
    let items: Vec<serde_json::Value> = (0..findings)
        .map(|i| json!({"id": format!("f{i}"), "label": format!("Finding {i}")}))
        .collect();
    json!({
        "text": "A review finding goes beyond what PR #5850 set out to do. What should happen to it?",
        "explanation": "Choose what happens to each finding.",
        "answer_type": {
            "kind": "per_item_choice",
            "items": items,
            "choices": [
                SCOPE_GATE_CHOICE_IN_SCOPE,
                SCOPE_GATE_CHOICE_OUT_OF_SCOPE,
                SCOPE_GATE_CHOICE_FOLLOW_UP
            ],
            "subject": {
                "pr_number": 5850,
                "pr_url": pr_url,
                "work_item_id": "task_pr",
                "work_item_name": "Tidy the parser"
            }
        }
    })
    .to_string()
}

fn scope_question_record(id: &str, card: &str, findings: usize, answer: Option<&str>) -> HistoryOperatorQuestionRecord {
    let pr_url = "https://github.com/example/repo/pull/5850";
    HistoryOperatorQuestionRecord::builder()
        .id(id)
        .work_item_id(card)
        .status(if answer.is_some() { "answered" } else { "open" })
        .question_json(scope_question_json(findings, pr_url))
        .answered_by("human")
        .created_at("1790000001")
        .maybe_answer_json(answer.map(str::to_owned))
        .maybe_answered_at(answer.map(|_| "1790000003"))
        .build()
}

#[test]
fn answered_scope_gate_question_is_one_line_with_decision_links_and_answer() {
    let pr_url = "https://github.com/example/repo/pull/5850";
    let card = question_card("card", "pr_review:scope:task_pr:prop_1", 5850);
    let owner = owner_task("task_pr", "Tidy the parser", pr_url);
    let answer = json!({"kind": "per_item_choice", "choices": {"f0": SCOPE_GATE_CHOICE_OUT_OF_SCOPE}}).to_string();
    let question = scope_question_record("oq_1", "card", 1, Some(&answer));
    let rows = vec![
        HistoryAuditRow {
            detail: Some(json!({"question_id": "oq_1"}).to_string()),
            ..row(3, "card", "owner_question", None, Some("answered"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            basis: "operator_question_archive rpc:answer".into(),
            reason_code: Some("operator_question_archive".into()),
            ..row(4, "card", "status", Some("blocked"), Some("archived"))
        },
    ];
    let snap = ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![card, owner])
        .operator_questions(vec![question])
        .maybe_scan_first_id(Some(4))
        .maybe_scan_last_id(Some(3))
        .build();
    let feed = build(&snap);
    assert_eq!(feed.events.len(), 1, "events: {:?}", feed.events);
    let event = &feed.events[0];
    assert_eq!(event.event.kind, Kind::DecisionRecorded);
    assert_eq!(
        event.event.title,
        "You answered a question about PR #5850: Out of scope: drop"
    );
    assert!(event.event.detail.as_deref().unwrap().contains("Question:"));
    assert_eq!(event.event.metadata.get("answer"), Some(&json!("Out of scope: drop")));
    assert!(event.event.metadata.contains_key("question"));
    assert!(
        event
            .event
            .links
            .iter()
            .any(|link| link.kind == boss_protocol::WorkItemHistoryLinkKind::PullRequest && link.target == pr_url)
    );
    assert!(
        event
            .event
            .links
            .iter()
            .any(|link| { link.kind == boss_protocol::WorkItemHistoryLinkKind::WorkItem && link.target == "task_pr" })
    );
    assert!(
        feed.events
            .iter()
            .all(|event| event.event.kind != Kind::WorkItemArchived)
    );
}

#[test]
fn answered_scope_gate_question_with_several_findings_summarises_the_choices() {
    let card = question_card("card", "pr_review:scope:task_pr:prop_1", 5850);
    let owner = owner_task(
        "task_pr",
        "Tidy the parser",
        "https://github.com/example/repo/pull/5850",
    );
    let answer = json!({
        "kind": "per_item_choice",
        "choices": {
            "f0": SCOPE_GATE_CHOICE_IN_SCOPE,
            "f1": SCOPE_GATE_CHOICE_IN_SCOPE,
            "f2": SCOPE_GATE_CHOICE_OUT_OF_SCOPE
        }
    })
    .to_string();
    let question = scope_question_record("oq_1", "card", 3, Some(&answer));
    let rows = vec![
        HistoryAuditRow {
            detail: Some(json!({"question_id": "oq_1"}).to_string()),
            ..row(3, "card", "owner_question", None, Some("answered"))
        },
        HistoryAuditRow {
            actor: "human".into(),
            basis: "operator_question_archive rpc:answer".into(),
            ..row(4, "card", "status", Some("blocked"), Some("archived"))
        },
    ];
    let snap = ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![card, owner])
        .operator_questions(vec![question])
        .maybe_scan_first_id(Some(4))
        .maybe_scan_last_id(Some(3))
        .build();
    let feed = build(&snap);
    assert_eq!(feed.events.len(), 1, "events: {:?}", feed.events);
    assert_eq!(
        feed.events[0].event.title,
        "You answered a question about PR #5850: 2 added to a revision, 1 dropped"
    );
    assert_eq!(
        feed.events[0].event.metadata.get("answers"),
        Some(&json!({
            "f0": SCOPE_GATE_CHOICE_IN_SCOPE,
            "f1": SCOPE_GATE_CHOICE_IN_SCOPE,
            "f2": SCOPE_GATE_CHOICE_OUT_OF_SCOPE
        }))
    );
}

#[test]
fn withdrawn_merge_decision_question_says_so_with_reason_and_no_archive() {
    for cause in [
        boss_engine_storage_values::work_item_history::QUESTION_CARD_ARCHIVE_RETIRED_CAUSE,
        boss_engine_storage_values::work_item_history::QUESTION_CARD_ARCHIVE_SUPERSEDED_CAUSE,
    ] {
        let pr_url = "https://github.com/example/repo/pull/5850";
        let card = question_card("card", "merge_intent:decision:task_pr:mi_1:abc123", 5850);
        let owner = owner_task("task_pr", "Tidy the parser", pr_url);
        let question = HistoryOperatorQuestionRecord::builder()
            .id("oq_w")
            .work_item_id("card")
            .status("withdrawn")
            .question_json(
                json!({
                    "text": "PR #5850 needs confirmation before merging. What should happen to the merge request?",
                    "explanation": "Explain.",
                    "answer_type": {
                        "kind": "multiple_choice",
                        "choices": ["Merge this pull request", "Leave in review without merging"]
                    }
                })
                .to_string(),
            )
            .withdrawn_reason("superseded by newer pull request commit")
            .withdrawn_at("1790000005")
            .created_at("1790000001")
            .build();
        let rows = vec![
            HistoryAuditRow {
                detail: Some(
                    json!({
                        "question_id": "oq_w",
                        "status": "withdrawn",
                        "withdrawn_reason": "superseded by newer pull request commit"
                    })
                    .to_string(),
                ),
                ..row(5, "card", "owner_question", None, Some("closed"))
            },
            HistoryAuditRow {
                actor: "engine".into(),
                changed_at: "1790000306".into(),
                basis: cause.into(),
                ..row(6, "card", "status", Some("blocked"), Some("archived"))
            },
        ];
        let snap = ActivityFeedSnapshot::builder()
            .context_rows(rows)
            .tasks(vec![card, owner])
            .operator_questions(vec![question])
            .maybe_scan_first_id(Some(6))
            .maybe_scan_last_id(Some(5))
            .build();
        let feed = build(&snap);
        assert_eq!(feed.events.len(), 1, "events: {:?}", feed.events);
        let event = &feed.events[0];
        assert_eq!(event.event.kind, Kind::AttentionResolved);
        assert_eq!(
            event.event.title,
            "Question withdrawn about PR #5850: superseded by newer pull request commit"
        );
        assert!(
            event
                .event
                .detail
                .as_deref()
                .unwrap()
                .contains("superseded by newer pull request commit")
        );
        assert!(
            feed.events
                .iter()
                .all(|event| event.event.kind != Kind::WorkItemArchived)
        );
    }
}

#[test]
fn ordinary_archived_task_still_shows_archive_with_reason_and_actor() {
    let root = HistoryTaskRecord::builder()
        .id("root")
        .short_id(1)
        .name("Real work")
        .kind("chore")
        .status("archived")
        .created_at("1790000000")
        .updated_at("1790000010")
        .created_via("cli")
        .archived_reason("duplicate of the shipped change")
        .archived_by("manual_status_change")
        .product_id("prod")
        .product_name("Product")
        .product_slug("product")
        .build();
    let rows = vec![HistoryAuditRow {
        actor: "human".into(),
        basis: "manual_status_change".into(),
        ..row(1, "root", "status", Some("todo"), Some("archived"))
    }];
    let snap = ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![root])
        .maybe_scan_first_id(Some(1))
        .maybe_scan_last_id(Some(1))
        .build();
    let feed = build(&snap);
    assert_eq!(feed.events.len(), 1, "events: {:?}", feed.events);
    let event = &feed.events[0];
    assert_eq!(event.event.kind, Kind::WorkItemArchived);
    assert_eq!(event.event.title, "Someone archived a task");
    assert_eq!(event.event.detail.as_deref(), Some("duplicate of the shipped change"));
    assert_eq!(event.event.actor.as_deref(), Some("human"));
}

#[test]
fn legacy_answered_question_card_without_answer_row_reads_from_its_archive_row() {
    let card = question_card("card", "pr_review:scope:task_pr:prop_1", 5850);
    let owner = owner_task(
        "task_pr",
        "Tidy the parser",
        "https://github.com/example/repo/pull/5850",
    );
    let answer = json!({"kind": "per_item_choice", "choices": {"f0": SCOPE_GATE_CHOICE_OUT_OF_SCOPE}}).to_string();
    let question = scope_question_record("oq_1", "card", 1, Some(&answer));
    let rows = vec![HistoryAuditRow {
        actor: "human".into(),
        changed_at: "1790000008".into(),
        basis: "manual_status_change".into(),
        ..row(4, "card", "status", Some("blocked"), Some("archived"))
    }];
    let snap = ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![card, owner])
        .operator_questions(vec![question])
        .maybe_scan_first_id(Some(4))
        .maybe_scan_last_id(Some(4))
        .build();
    let feed = build(&snap);
    assert_eq!(feed.events.len(), 1, "events: {:?}", feed.events);
    assert_eq!(
        feed.events[0].event.title,
        "You answered a question about PR #5850: Out of scope: drop"
    );
    assert_eq!(feed.events[0].ledger_id, 4);
}

#[test]
fn legacy_question_archive_matching_is_bounded_and_does_not_cross_restores() {
    for status in ["answered", "withdrawn"] {
        for (delay, restore, answer_row, expected_decisions, expected_archives) in [
            (5, false, false, 1, 0),
            (5, false, true, 1, 0),
            (-1, false, false, 0, 1),
            (301, false, false, 0, 1),
            (5, true, false, 0, 1),
        ] {
            let card = question_card("card", "pr_review:scope:task_pr:prop_1", 5850);
            let answer =
                json!({"kind": "per_item_choice", "choices": {"f0": SCOPE_GATE_CHOICE_OUT_OF_SCOPE}}).to_string();
            let mut question = scope_question_record("oq_1", "card", 1, Some(&answer));
            question.status = status.into();
            question.withdrawn_at = Some("1790000003".into());
            let mut rows = vec![HistoryAuditRow {
                actor: "human".into(),
                changed_at: (1_790_000_003 + delay).to_string(),
                basis: "rpc:answer".into(),
                ..row(6, "card", "status", Some("blocked"), Some("archived"))
            }];
            if restore {
                rows.push(row(4, "card", "status", Some("archived"), Some("blocked")));
            }
            if answer_row {
                rows.push(HistoryAuditRow {
                    detail: Some(json!({"question_id": "oq_1", "status": status}).to_string()),
                    ..row(
                        3,
                        "card",
                        "owner_question",
                        None,
                        Some(if status == "answered" { "answered" } else { "closed" }),
                    )
                });
            }
            let snapshot = ActivityFeedSnapshot::builder()
                .context_rows(rows)
                .tasks(vec![card])
                .operator_questions(vec![question])
                .scan_first_id(6)
                .scan_last_id(1)
                .build();
            let feed = build(&snapshot);
            assert_eq!(
                feed.events
                    .iter()
                    .filter(|event| matches!(event.event.kind, Kind::DecisionRecorded | Kind::AttentionResolved))
                    .count(),
                expected_decisions,
                "{status}, delay={delay}, restore={restore}, answer_row={answer_row}: {:?}",
                feed.events
            );
            assert_eq!(
                feed.events
                    .iter()
                    .filter(|event| event.event.kind == Kind::WorkItemArchived)
                    .count(),
                expected_archives
            );
        }
    }
}

#[test]
fn legacy_resolution_only_suppresses_the_first_archive() {
    let card = question_card("card", "pr_review:scope:task_pr:prop_1", 5850);
    let answer = json!({"kind": "per_item_choice", "choices": {"f0": SCOPE_GATE_CHOICE_OUT_OF_SCOPE}}).to_string();
    let question = scope_question_record("oq_1", "card", 1, Some(&answer));
    let rows = vec![
        row(5, "card", "status", Some("blocked"), Some("archived")),
        row(6, "card", "status", Some("archived"), Some("blocked")),
        row(7, "card", "status", Some("blocked"), Some("archived")),
    ];
    let snapshot = ActivityFeedSnapshot::builder()
        .context_rows(rows)
        .tasks(vec![card])
        .operator_questions(vec![question])
        .scan_first_id(7)
        .scan_last_id(1)
        .build();
    let feed = build(&snapshot);
    assert_eq!(
        feed.events
            .iter()
            .filter(|event| event.event.kind == Kind::DecisionRecorded)
            .count(),
        1
    );
    let archives: Vec<_> = feed
        .events
        .iter()
        .filter(|event| event.event.kind == Kind::WorkItemArchived)
        .collect();
    assert_eq!(archives.len(), 1);
    assert_eq!(archives[0].ledger_id, 7);
}

#[test]
fn archive_titles_name_audit_actors_and_legacy_archive_provenance() {
    for (actor, title) in [
        ("human", "Someone archived a task"),
        ("engine", "Boss engine archived a task"),
        ("boss", "Coordinator archived a task"),
        ("bg_coordinator", "Background coordinator archived a task"),
        ("", "Someone archived a task"),
        ("unknown", "Unknown archived a task"),
    ] {
        let mut audit = row(1, "root", "status", Some("todo"), Some("archived"));
        audit.actor = actor.into();
        let snapshot = ActivityFeedSnapshot::builder()
            .context_rows(vec![audit])
            .tasks(vec![task("root", "chore", None)])
            .scan_first_id(1)
            .scan_last_id(1)
            .build();
        assert_eq!(build(&snapshot).events[0].event.title, title);
    }
    for (actor, title) in [
        (Some("manual_status_change"), "Someone archived a task"),
        (Some("engine_status_change"), "Boss engine archived a task"),
        (Some("boss_status_change"), "Coordinator archived a task"),
        (
            Some("bg_coordinator_status_change"),
            "Background coordinator archived a task",
        ),
        (Some("unrecognised_mechanism"), "Someone archived a task"),
        (None, "Someone archived a task"),
    ] {
        let mut root = task("root", "chore", None);
        root.status = "archived".into();
        root.archived_by = actor.map(str::to_owned);
        root.archived_reason = Some("duplicate".into());
        let snapshot = boss_engine_storage_values::work_item_history::WorkItemHistorySnapshot::builder()
            .requested_work_item_id("root")
            .root(root)
            .build();
        let history = crate::build_work_item_history(&snapshot, false, 1_790_000_010);
        let archive = history
            .events
            .iter()
            .find(|event| event.kind == Kind::WorkItemArchived)
            .unwrap();
        assert_eq!(archive.title, title);
        assert_eq!(archive.detail.as_deref(), Some("duplicate"));
    }
}

#[test]
fn created_event_uses_recorded_provenance_and_links_recorded_sources() {
    let mut root = task("root", "task", None);
    root.created_via = "cli".into();
    root.provenance = Some(Box::new(
        boss_protocol::WorkProvenance::builder()
            .creator_kind(boss_protocol::WorkProvenanceCreatorKind::CoordinatorChat)
            .creator_label("Coordinator chat")
            .created_at("1790000000")
            .summary("Coordinator created a task")
            .creator_actor("boss")
            .sources(vec![
                boss_protocol::WorkProvenanceSource::CoordinatorChat {
                    session_id: Some("sess_1".into()),
                    generation_id: Some("gen_1".into()),
                    message_id: Some("msg_1".into()),
                    sent_at: Some("1790000000".into()),
                    transport: Some("chat".into()),
                },
                boss_protocol::WorkProvenanceSource::WorkItem {
                    id: "origin_item".into(),
                    short_id: Some(9),
                    product_id: Some("prod".into()),
                    product_slug: Some("product".into()),
                    name: Some("Origin work".into()),
                    unavailable: false,
                },
                boss_protocol::WorkProvenanceSource::DesignDoc {
                    path: "docs/plan.md".into(),
                    repo_remote_url: Some("https://github.com/acme/repo".into()),
                    git_ref: Some("main".into()),
                    web_url: Some("https://github.com/acme/repo/blob/main/docs/plan.md".into()),
                },
            ])
            .build(),
    ));
    let rows = vec![row(1, "root", "status", None, Some("todo"))];
    let feed = build(&snapshot(rows, vec![root]));
    let created = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemCreated)
        .unwrap();
    assert_eq!(created.event.title, "Coordinator created a task");
    assert_eq!(created.event.actor.as_deref(), Some("boss"));
    assert!(created.event.links.iter().any(|link| {
        link.kind == boss_protocol::WorkItemHistoryLinkKind::CoordinatorChat
            && link.target.contains("sess_1")
            && link.target.contains("msg_1")
    }));
    assert!(
        created.event.links.iter().any(|link| {
            link.kind == boss_protocol::WorkItemHistoryLinkKind::WorkItem && link.target == "origin_item"
        })
    );
    assert!(created.event.links.iter().any(|link| {
        link.kind == boss_protocol::WorkItemHistoryLinkKind::Origin
            && link.target == "https://github.com/acme/repo/blob/main/docs/plan.md"
    }));
}

#[test]
fn old_created_via_only_item_keeps_the_legacy_created_wording() {
    for (via, expected) in [
        ("cli", "Work item created from the command line"),
        ("unknown", "Origin unavailable (legacy item)"),
        ("", "Origin unavailable (legacy item)"),
        ("engine_auto", "Work item created automatically"),
        ("mac_app", "Work item created in the Boss app"),
    ] {
        let mut root = task("root", "task", None);
        root.created_via = via.into();
        root.provenance = Some(Box::new(
            boss_protocol::WorkProvenance::builder()
                .creator_kind(boss_protocol::WorkProvenanceCreatorKind::LegacyUnknown)
                .creator_label("Unknown")
                .availability(if via.is_empty() || via == "unknown" {
                    boss_protocol::WorkProvenanceAvailability::Legacy
                } else {
                    boss_protocol::WorkProvenanceAvailability::Unavailable
                })
                .created_via(via)
                .created_at("1790000000")
                .summary(expected)
                .build(),
        ));
        let rows = vec![row(1, "root", "status", None, Some("todo"))];
        let feed = build(&snapshot(rows, vec![root]));
        let created = feed
            .events
            .iter()
            .find(|event| event.event.kind == Kind::WorkItemCreated)
            .unwrap();
        assert_eq!(created.event.title, expected, "via={via}");
        assert!(!created.event.title.to_lowercase().contains("you"), "via={via}");
    }
}

#[test]
fn worker_peer_archive_with_human_actor_is_not_worded_as_you() {
    let root = task("root", "task", None);
    let mut archived = row(2, "root", "status", Some("todo"), Some("archived"));
    archived.actor = "human".into();
    archived.basis = "rpc:update_task peer=worker:exec_1 pid=1234 session=s1 request=r1".into();
    let feed = build(&snapshot(vec![archived], vec![root]));
    let event = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemArchived)
        .unwrap();
    assert_eq!(event.event.title, "Agent archived a task");
    assert!(!event.event.title.to_lowercase().contains("you"));
}

#[test]
fn merge_accepted_and_cancelled_name_actor_and_basis() {
    let root = task("root", "task", None);
    let mut accepted = row(
        2,
        "root",
        "merge_intent",
        None,
        Some(&json!({"event":"accepted","pr_url":PR}).to_string()),
    );
    accepted.actor = "boss".into();
    accepted.basis = "rpc:accept_merge peer=socket_client pid=10".into();
    let mut cleared = row(
        3,
        "root",
        "merge_intent",
        None,
        Some(&json!({"event":"cleared","pr_url":PR}).to_string()),
    );
    cleared.actor = "human".into();
    cleared.basis = "rpc:cancel_merge peer=mac_app pid=20".into();
    cleared.reason_code = Some("withdrawn_by_user".into());
    let feed = build(&snapshot(vec![accepted, cleared], vec![root]));
    let accepted_event = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::MergeRequested)
        .unwrap();
    assert_eq!(accepted_event.event.title, "Coordinator set PR #7 to merge");
    let cleared_event = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::MergeCancelled)
        .unwrap();
    assert_eq!(
        cleared_event.event.title,
        "You cancelled merging PR #7 — you withdrew the request"
    );
}

#[test]
fn engine_stamped_user_withdrawal_does_not_name_the_engine() {
    let root = task("root", "task", None);
    let mut cleared = row(
        3,
        "root",
        "merge_intent",
        None,
        Some(&json!({"event":"cleared","pr_url":PR}).to_string()),
    );
    cleared.actor = "engine".into();
    cleared.basis = "merge_intent::end_by_id caller=work.rs:1".into();
    cleared.reason_code = Some("withdrawn_by_user".into());
    let feed = build(&snapshot(vec![cleared], vec![root]));
    let cleared_event = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::MergeCancelled)
        .unwrap();
    assert_eq!(
        cleared_event.event.title,
        "Merge cancelled: PR #7 — you withdrew the request"
    );
    assert!(!cleared_event.event.title.contains("Boss engine"));
}

#[test]
fn delete_restore_and_wake_schedule_use_recorded_peer_basis() {
    for (basis, expected_subject, expected_phrase) in [
        ("peer=mac_app pid=20", "You", "you"),
        ("peer=worker:exec_1 pid=21", "Agent", "an agent"),
    ] {
        let root = task("root", "task", None);
        let mut deleted = row(2, "root", "deleted_at", None, Some("1790000100"));
        deleted.actor = "human".into();
        deleted.basis = format!("task_deleted {basis}");
        let mut restored = row(3, "root", "deleted_at", Some("1790000100"), None);
        restored.actor = "human".into();
        restored.basis = format!("restore_task {basis}");
        let mut scheduled = row(
            4,
            "root",
            "park_schedule",
            None,
            Some(&json!({"event":"scheduled","wake_at":1_790_086_400}).to_string()),
        );
        scheduled.actor = "human".into();
        scheduled.basis = format!("rpc:park_work_item {basis}");
        let feed = build(&snapshot(vec![deleted, restored], vec![root.clone()]));

        let del_event = feed
            .events
            .iter()
            .find(|event| event.event.kind == Kind::WorkItemDeleted)
            .unwrap();
        assert_eq!(del_event.event.title, format!("{expected_subject} deleted a task"));
        assert_eq!(
            del_event.event.detail.as_deref(),
            Some(format!("Deleted by {expected_phrase}").as_str())
        );

        let res_event = feed
            .events
            .iter()
            .find(|event| event.event.kind == Kind::WorkItemRestored)
            .unwrap();
        assert_eq!(res_event.event.title, format!("{expected_subject} restored a task"));
        assert_eq!(
            res_event.event.detail.as_deref(),
            Some(format!("Restored by {expected_phrase}").as_str())
        );

        let timeline = build_work_item_history(
            &boss_engine_storage_values::work_item_history::WorkItemHistorySnapshot {
                requested_work_item_id: "root".into(),
                root: root.clone(),
                audit_rows: vec![scheduled],
                ..Default::default()
            },
            false,
            1_790_100_000,
        );
        let wake_event = timeline
            .events
            .iter()
            .find(|event| event.kind == Kind::ParkScheduleChanged)
            .unwrap();
        assert!(
            wake_event.title.starts_with(expected_subject),
            "expected {expected_subject} prefix, got: {}",
            wake_event.title
        );
    }
}

#[test]
fn boss_status_change_has_no_contradicting_worker_detail_and_uses_item_kind() {
    let root = task("root", "task", None);
    let mut archived = row(2, "root", "status", Some("in_review"), Some("archived"));
    archived.actor = "boss".into();
    archived.basis = "boss_status_change".into();
    let feed = build(&snapshot(vec![archived], vec![root]));
    let event = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemArchived)
        .unwrap();
    assert_eq!(event.event.title, "Coordinator archived a task");
    assert_eq!(event.event.detail, None);
}

#[test]
fn source_transcript_and_document_links_carry_owning_item_and_doc_context() {
    let mut root = task("new_item", "task", None);
    root.provenance = Some(Box::new(
        boss_protocol::WorkProvenance::builder()
            .creator_kind(boss_protocol::WorkProvenanceCreatorKind::Worker)
            .creator_label("Worker")
            .created_at("1790000000")
            .summary("Agent on origin created a task")
            .sources(vec![
                boss_protocol::WorkProvenanceSource::WorkerExecution {
                    execution_id: "exec_origin".into(),
                    work_item_id: Some("origin_task".into()),
                },
                boss_protocol::WorkProvenanceSource::DesignDoc {
                    path: "docs/plan.md".into(),
                    repo_remote_url: Some("https://github.com/acme/repo".into()),
                    git_ref: Some("main".into()),
                    web_url: None,
                },
            ])
            .build(),
    ));
    let feed = build(&snapshot(
        vec![row(1, "new_item", "status", None, Some("todo"))],
        vec![root],
    ));
    let created = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemCreated)
        .unwrap();
    let transcript = created
        .event
        .links
        .iter()
        .find(|link| link.kind == boss_protocol::WorkItemHistoryLinkKind::Transcript)
        .unwrap();
    let transcript_json: serde_json::Value = serde_json::from_str(&transcript.target).unwrap();
    assert_eq!(transcript_json["execution_id"], "exec_origin");
    assert_eq!(transcript_json["work_item_id"], "origin_task");
    let doc = created
        .event
        .links
        .iter()
        .find(|link| link.kind == boss_protocol::WorkItemHistoryLinkKind::Document)
        .unwrap();
    let doc_json: serde_json::Value = serde_json::from_str(&doc.target).unwrap();
    assert_eq!(doc_json["path"], "docs/plan.md");
    assert_eq!(doc_json["repo_remote_url"], "https://github.com/acme/repo");
    assert_eq!(doc_json["git_ref"], "main");
}

#[test]
fn investigation_creation_and_archive_use_an_article() {
    assert_eq!(
        boss_protocol::direct_creation_sentence(
            boss_protocol::WorkProvenanceCreatorKind::HumanApp,
            Some("mac_app"),
            "investigation",
            None,
        ),
        "You created an investigation in the app"
    );
    let root = task("root", "investigation", None);
    let mut archived = row(2, "root", "status", Some("todo"), Some("archived"));
    archived.actor = "boss".into();
    let feed = build(&snapshot(vec![archived], vec![root]));
    let event = feed
        .events
        .iter()
        .find(|event| event.event.kind == Kind::WorkItemArchived)
        .unwrap();
    assert_eq!(event.event.title, "Coordinator archived an investigation");
    assert_eq!(
        crate::archive_provenance_title(Some("manual_status_change"), "investigation"),
        "Someone archived an investigation"
    );
}
