//! Cross-item Activity feed assembly.
//!
//! The feed is a projection of `task_status_audit`, not a second event store.
//! Selection, grouping, importance and wording live here; the per-item history
//! builder supplies the shared row wording (`build_audit_event`) and the
//! created-event wording (`build_created_event`), so the two surfaces cannot
//! drift.

use std::collections::{BTreeMap, HashMap, HashSet};

use boss_engine_storage_values::work_item_history::{
    ActivityFeedSnapshot, GUIDE_DISPATCH_FAILED_BASIS, HistoryAuditRow, HistoryOperatorQuestionRecord,
    HistoryTaskRecord, PR_REVIEW_DISPATCH_FAILED_BASIS, QUESTION_CARD_ARCHIVE_ANSWERED_CAUSE,
    QUESTION_CARD_ARCHIVE_RETIRED_CAUSE, QUESTION_CARD_ARCHIVE_SUPERSEDED_CAUSE, QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE,
    QUESTION_CARD_MERGE_DECISION_PREFIX, QUESTION_CARD_SCOPE_GATE_PREFIX, SCOPE_GATE_CHOICE_FOLLOW_UP,
    SCOPE_GATE_CHOICE_IN_SCOPE, SCOPE_GATE_CHOICE_OUT_OF_SCOPE, START_EXECUTION_RUN_BASIS, question_card_owner_id,
};
use boss_protocol::{
    ActivityCursor, ActivityEvent, ActivityFeed, ActivityFeedQuery, ActivityImportance, ActivityProduct,
    OperatorAnswer, OperatorAnswerType, OperatorQuestion, WorkItemHistoryEvent, WorkItemHistoryEventKind,
    WorkItemHistoryLink, WorkItemHistoryLinkKind,
};
use serde_json::{Value, json};

use crate::{build_audit_event, build_created_event, drafts, parse_timestamp_or_record_bad, pr_link, short_pr_label};

pub use boss_protocol::ACTIVITY_CURSOR_EPOCH;

/// Builds one newest-first page. Grouping is computed from each family's
/// context rows, then restricted to the scanned ledger window, so the result
/// does not depend on where a page boundary happens to fall.
pub fn build_activity_feed(snapshot: &ActivityFeedSnapshot, query: &ActivityFeedQuery) -> ActivityFeed {
    let tasks: HashMap<&str, &HistoryTaskRecord> = snapshot.tasks.iter().map(|task| (task.id.as_str(), task)).collect();
    let mut by_root: HashMap<String, Vec<&HistoryAuditRow>> = HashMap::new();
    for row in &snapshot.context_rows {
        let Some(root) = root_id_for(row, &tasks) else {
            continue;
        };
        by_root.entry(root).or_default().push(row);
    }

    let (scan_lo, scan_hi) = match (snapshot.scan_last_id, snapshot.scan_first_id) {
        (Some(lo), Some(hi)) => (lo, hi),
        _ => (0, -1),
    };

    let mut events: Vec<ActivityEvent> = Vec::new();
    for (root_id, mut rows) in by_root {
        rows.sort_by_key(|row| row.id);
        rows.dedup_by_key(|row| row.id);
        let Some(root) = tasks.get(root_id.as_str()).copied() else {
            continue;
        };
        let product = product_for(root).or_else(|| {
            rows.iter()
                .find_map(|row| tasks.get(row.work_item_id.as_str()).copied())
                .and_then(product_for)
        });
        let Some(product) = product else {
            continue;
        };
        let root_is_revision = root.kind == "revision";
        let root_rows: Vec<&HistoryAuditRow> = rows.iter().copied().filter(|row| row.work_item_id == root_id).collect();
        let card_activity = question_card_activity(root, &root_rows, &snapshot.operator_questions, &tasks);
        for (ledger_id, event) in &card_activity.resolution_events {
            if *ledger_id >= scan_lo && *ledger_id <= scan_hi {
                events.push(wrap(
                    event.clone(),
                    *ledger_id,
                    ActivityImportance::Normal,
                    root,
                    &product,
                ));
            }
        }

        if !root_is_revision {
            append_created(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_started_resumed(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_pr_events(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_merge_events(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_lifecycle_events(
                &mut events,
                root,
                &root_rows,
                &product,
                scan_lo,
                scan_hi,
                &card_activity.suppress_archive_row_ids,
            );
        }
        append_activity_rows(
            &mut events,
            root,
            &rows,
            &product,
            scan_lo,
            scan_hi,
            &card_activity.handled_row_ids,
        );
        append_failure_events(&mut events, root, &rows, &tasks, &product, scan_lo, scan_hi);
    }

    events.retain(|event| {
        query
            .product_id
            .as_deref()
            .is_none_or(|product_id| event.product.id == product_id)
            && matches_kind_or_category(event, query)
            && query.importance.is_none_or(|importance| event.importance == importance)
    });
    events.sort_by(|a, b| b.ledger_id.cmp(&a.ledger_id).then_with(|| a.event.id.cmp(&b.event.id)));

    let limit = if query.limit == 0 { 50 } else { query.limit };
    let truncated = events.len() > limit;
    if truncated {
        events.truncate(limit);
    }
    let next_seq = if truncated {
        events.last().map(|event| event.ledger_id)
    } else {
        snapshot.next_cursor
    };
    let next_cursor = next_seq.filter(|seq| *seq > 0).map(|seq| ActivityCursor {
        epoch_id: ACTIVITY_CURSOR_EPOCH.to_owned(),
        seq,
    });
    ActivityFeed { events, next_cursor }
}

fn root_id_for(row: &HistoryAuditRow, tasks: &HashMap<&str, &HistoryTaskRecord>) -> Option<String> {
    let mut current = tasks.get(row.work_item_id.as_str()).copied()?;
    let mut seen = HashSet::new();
    loop {
        if !seen.insert(current.id.clone()) {
            return Some(current.id.clone());
        }
        if current.kind != "revision" {
            return Some(current.id.clone());
        }
        match current.parent_task_id.as_deref() {
            Some(parent) => match tasks.get(parent) {
                Some(parent_task) => current = parent_task,
                None => return Some(parent.to_owned()),
            },
            None => return Some(current.id.clone()),
        }
    }
}

fn product_for(task: &HistoryTaskRecord) -> Option<ActivityProduct> {
    Some(ActivityProduct {
        id: task.product_id.clone()?,
        name: task.product_name.clone().unwrap_or_default(),
        slug: task.product_slug.clone().unwrap_or_default(),
    })
}

fn row_time(row: &HistoryAuditRow) -> (Option<i64>, Option<String>, BTreeMap<String, Value>) {
    let mut metadata = BTreeMap::new();
    let (ts, raw_bad) = parse_timestamp_or_record_bad(&row.changed_at);
    if let Some(bad) = raw_bad {
        metadata.insert("raw_timestamp".into(), json!(bad));
    }
    (ts.as_ref().map(|t| t.epoch_s), ts.map(|t| t.rfc3339), metadata)
}

fn base_metadata(row: &HistoryAuditRow) -> BTreeMap<String, Value> {
    let mut metadata = row_time(row).2;
    metadata.insert("audit_id".into(), json!(row.id));
    metadata.insert("property".into(), json!(row.property));
    metadata.insert("basis".into(), json!(row.basis));
    if let Some(reason) = &row.reason_code {
        metadata.insert("reason_code".into(), json!(reason));
    }
    if let Some(operation) = &row.operation_id {
        metadata.insert("operation_id".into(), json!(operation));
    }
    metadata
}

fn ensure_root_link(event: &mut WorkItemHistoryEvent, root: &HistoryTaskRecord) {
    if !event
        .links
        .iter()
        .any(|link| link.kind == WorkItemHistoryLinkKind::WorkItem && link.target == root.id)
    {
        event.links.push(WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::WorkItem,
            label: root.name.clone(),
            target: root.id.clone(),
        });
    }
}

fn wrap(
    mut event: WorkItemHistoryEvent,
    ledger_id: i64,
    importance: ActivityImportance,
    root: &HistoryTaskRecord,
    product: &ActivityProduct,
) -> ActivityEvent {
    event.work_item_id = root.id.clone();
    event.work_item_short_id = root.short_id;
    for link in &mut event.links {
        if link.kind == WorkItemHistoryLinkKind::PullRequest
            && !root.name.is_empty()
            && root.pr_url.as_deref() == Some(link.target.as_str())
        {
            link.label = root.name.clone();
        }
    }
    ensure_root_link(&mut event, root);
    debug_assert!(
        event.kind.activity_category().is_some(),
        "activity feed emitted {:?} without a category",
        event.kind
    );
    ActivityEvent {
        event,
        ledger_id,
        importance,
        product: product.clone(),
        actors: Vec::new(),
    }
}

fn matches_kind_or_category(event: &ActivityEvent, query: &ActivityFeedQuery) -> bool {
    if query.kinds.is_empty() && query.categories.is_empty() {
        return true;
    }
    (!query.kinds.is_empty() && query.kinds.contains(&event.event.kind))
        || (!query.categories.is_empty()
            && event
                .event
                .kind
                .activity_category()
                .is_some_and(|category| query.categories.contains(&category)))
}

fn append_created(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
) {
    let Some(row) = rows
        .iter()
        .filter(|row| {
            row.property == "status"
                && row.old_value.is_none()
                && row.new_value.is_some()
                && row.basis != "unknown_legacy"
                && !row.age_is_lower_bound
        })
        .min_by_key(|row| row.id)
    else {
        return;
    };
    if row.id < scan_lo || row.id > scan_hi {
        return;
    }
    let mut event = build_created_event(root, root.source_automation_name.as_deref());
    event.id = format!("audit:{}", row.id);
    event.actor = root
        .provenance
        .as_deref()
        .and_then(|provenance| provenance.creator_actor.clone())
        .or_else(|| Some(row.actor.clone()));
    let (epoch, rfc, mut metadata) = row_time(row);
    metadata.insert("audit_id".into(), json!(row.id));
    metadata.insert("property".into(), json!(row.property));
    metadata.insert("basis".into(), json!(row.basis));
    event.metadata.extend(metadata);
    event.occurred_at_epoch_s = epoch;
    event.occurred_at_rfc3339 = rfc;
    events.push(wrap(event, row.id, ActivityImportance::Normal, root, product));
}

fn status_rows<'a>(rows: &[&'a HistoryAuditRow], root_id: &str) -> Vec<&'a HistoryAuditRow> {
    rows.iter()
        .copied()
        .filter(|row| row.work_item_id == root_id && row.property == "status")
        .collect()
}

fn append_started_resumed(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
) {
    let statuses = status_rows(rows, &root.id);
    let first_active = statuses
        .iter()
        .filter(|row| row.old_value.is_some() && row.new_value.as_deref() == Some("active"))
        .map(|row| row.id)
        .min();
    for row in &statuses {
        if row.new_value.as_deref() != Some("active") || row.old_value.is_none() {
            continue;
        }
        // `archived -> active` emits a Restored event in `append_lifecycle_events`
        // with the same `audit:{id}` id; do not emit a duplicate Started/Resumed.
        if row.old_value.as_deref() == Some("archived") {
            continue;
        }
        let kind = if Some(row.id) == first_active {
            WorkItemHistoryEventKind::WorkItemStarted
        } else {
            if !is_real_resume(row, &statuses) {
                continue;
            }
            WorkItemHistoryEventKind::WorkItemResumed
        };
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        let noun = boss_protocol::work_item_kind_with_article(&root.kind);
        let title = if row.basis == START_EXECUTION_RUN_BASIS {
            // The engine is the writer of a run-start row, not necessarily
            // who asked for the run; the actor chips name the requester.
            if kind == WorkItemHistoryEventKind::WorkItemStarted {
                "Started work".to_owned()
            } else {
                "Resumed work".to_owned()
            }
        } else {
            let subject = boss_protocol::actor_subject_with_basis(&row.actor, Some(&row.basis));
            if kind == WorkItemHistoryEventKind::WorkItemStarted {
                format!("{subject} started {noun}")
            } else {
                format!("{subject} resumed work on {noun}")
            }
        };
        let (epoch, rfc, _) = row_time(row);
        let mut metadata = base_metadata(row);
        if let Some(old) = &row.old_value {
            metadata.insert("previous_status".into(), json!(old));
        }
        let event = WorkItemHistoryEvent::builder()
            .id(format!("audit:{}", row.id))
            .work_item_id(&root.id)
            .kind(kind)
            .actor(&row.actor)
            .title(title.clone())
            .metadata(metadata)
            .maybe_occurred_at_epoch_s(epoch)
            .maybe_occurred_at_rfc3339(rfc)
            .build();
        events.push(wrap(event, row.id, ActivityImportance::Normal, root, product));
    }
}

/// True when `row` is a move back to `active` after an earlier `active` row
/// and the status rows between them include a real stop.
fn is_real_resume(row: &HistoryAuditRow, statuses: &[&HistoryAuditRow]) -> bool {
    if row.property != "status" || row.new_value.as_deref() != Some("active") || row.old_value.is_none() {
        return false;
    }
    let Some(prev_active_id) = statuses
        .iter()
        .filter(|candidate| candidate.id < row.id && candidate.new_value.as_deref() == Some("active"))
        .map(|candidate| candidate.id)
        .max()
    else {
        return false;
    };
    let between: Vec<&HistoryAuditRow> = statuses
        .iter()
        .copied()
        .filter(|candidate| candidate.id > prev_active_id && candidate.id < row.id)
        .collect();
    really_stopped(&between, row)
}

/// Retry/dispatch churn moves `active -> todo -> active` without the work
/// really stopping. Only a stop a person would recognise counts: a block, a
/// move to review or a terminal state anywhere since the previous `active`,
/// or a human moving the item to backlog.
fn really_stopped(between: &[&HistoryAuditRow], resumed: &HistoryAuditRow) -> bool {
    if between.iter().any(|row| {
        matches!(
            row.new_value.as_deref(),
            Some("blocked" | "in_review" | "done" | "archived")
        ) || (row.new_value.as_deref() == Some("todo") && row.actor == "human")
    }) {
        return true;
    }
    matches!(
        resumed.old_value.as_deref(),
        Some("blocked" | "in_review" | "done" | "archived")
    ) || (resumed.old_value.as_deref() == Some("todo") && resumed.actor == "human")
}

fn append_pr_events(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
) {
    let owned: Vec<HistoryAuditRow> = rows.iter().map(|row| (*row).clone()).collect();
    for row in rows {
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        let (kind, importance) = match row.property.as_str() {
            "pr_url" => {
                if row.old_value.as_deref().is_some_and(|old| !old.is_empty())
                    || row.new_value.as_deref().is_none_or(|new| new.is_empty())
                    || drafts::is_drafted_binding(row, &owned)
                {
                    continue;
                }
                (WorkItemHistoryEventKind::PrOpened, ActivityImportance::Key)
            }
            "pr_draft_created" => (WorkItemHistoryEventKind::PrDrafted, ActivityImportance::Normal),
            "pr_draft_published" => (WorkItemHistoryEventKind::PrPublished, ActivityImportance::Key),
            "pr_draft_returned" => (WorkItemHistoryEventKind::PrReturnedToDraft, ActivityImportance::Normal),
            _ => continue,
        };
        let Some(mut event) = build_audit_event(row, root.short_id, root.pr_url.as_deref(), &root.kind) else {
            continue;
        };
        event.kind = kind;
        events.push(wrap(event, row.id, importance, root, product));
    }
}

fn merge_payload(row: &HistoryAuditRow) -> Value {
    row.new_value
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or(Value::Null)
}

fn append_merge_events(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
) {
    let merge_rows: Vec<&HistoryAuditRow> = rows
        .iter()
        .copied()
        .filter(|row| row.property == "merge_intent")
        .collect();

    // Merge rows are folded by the same code as the per-item timeline, so
    // "merged once, however many rows describe it" and its wording are
    // identical in both surfaces.
    let folded = crate::merge::fold(
        merge_rows
            .iter()
            .filter_map(|row| build_audit_event(row, root.short_id, root.pr_url.as_deref(), &root.kind))
            .collect(),
        0,
    );
    let merged_prs: HashSet<String> = merge_rows
        .iter()
        .filter_map(|row| {
            let payload = merge_payload(row);
            let merged = matches!(payload.get("event").and_then(Value::as_str), Some("merged"))
                || (payload.get("event").and_then(Value::as_str) == Some("historical_state")
                    && payload.get("status").and_then(Value::as_str) == Some("merged"));
            merged.then(|| {
                payload
                    .get("pr_url")
                    .and_then(Value::as_str)
                    .or(root.pr_url.as_deref())
                    .unwrap_or_default()
                    .to_owned()
            })
        })
        .collect();
    for mut event in folded {
        let Some(ledger_id) = event.metadata.get("audit_id").and_then(Value::as_i64) else {
            continue;
        };
        if ledger_id < scan_lo || ledger_id > scan_hi {
            continue;
        }
        // An imported request may start with enqueued, without a press or
        // attempt row. Its queue entry then represents the accepted request.
        if event.kind == WorkItemHistoryEventKind::MergeQueued
            && event.metadata.get("merge_request_accepted") == Some(&json!(true))
        {
            event.kind = WorkItemHistoryEventKind::MergeRequested;
            let pr = event.links.iter().find(|link| link.target.contains("/pull/"));
            let label = pr.map(|link| short_pr_label(&link.target));
            event.title = crate::merge_intent_title(
                "accepted",
                label.as_deref(),
                "",
                event.actor.as_deref(),
                event.metadata.get("basis").and_then(Value::as_str),
            );
        }
        let importance = match event.kind {
            WorkItemHistoryEventKind::PrMerged => ActivityImportance::Key,
            // A request the person asked Boss to hold, not a bare press.
            WorkItemHistoryEventKind::MergeRequested
                if event.metadata.get("merge_request_accepted") == Some(&json!(true)) =>
            {
                ActivityImportance::Normal
            }
            WorkItemHistoryEventKind::MergeCancelled => ActivityImportance::Key,
            WorkItemHistoryEventKind::MergeDequeued => ActivityImportance::Normal,
            _ => continue,
        };
        event.id = format!("audit:{ledger_id}");
        events.push(wrap(event, ledger_id, importance, root, product));
    }

    // Normal merges are also visible as the `mark_chore_pr_merged` status
    // transition. Items that were already done, archived, or human-driven skip
    // that transition, so the merge-intent row is their only evidence. Both
    // paths collapse into the one event above; add the status fallback only
    // when no merge-intent row described this PR.
    let status_pr = root.pr_url.as_deref().unwrap_or_default();
    if !merged_prs.contains(status_pr) {
        for row in rows {
            if row.property != "status"
                || row.new_value.as_deref() != Some("done")
                || !row.basis.contains("mark_chore_pr_merged")
            {
                continue;
            }
            let Some(pr) = root.pr_url.as_deref() else {
                continue;
            };
            if row.id < scan_lo || row.id > scan_hi {
                continue;
            }
            let label = short_pr_label(pr);
            let (epoch, rfc, _) = row_time(row);
            let mut metadata = base_metadata(row);
            metadata.insert("pr_url".into(), json!(pr));
            let event = WorkItemHistoryEvent::builder()
                .id(format!("audit:{}", row.id))
                .work_item_id(&root.id)
                .kind(WorkItemHistoryEventKind::PrMerged)
                .actor(&row.actor)
                .title(format!("Pull request merged: {label}"))
                .links(vec![pr_link(pr)])
                .metadata(metadata)
                .maybe_occurred_at_epoch_s(epoch)
                .maybe_occurred_at_rfc3339(rfc)
                .build();
            events.push(wrap(event, row.id, ActivityImportance::Key, root, product));
        }
    }
}

fn append_activity_rows(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
    handled_row_ids: &HashSet<i64>,
) {
    let root_short_id = root.short_id;
    let root_pr_url = root.pr_url.as_deref();
    for row in rows {
        if row.id < scan_lo || row.id > scan_hi || handled_row_ids.contains(&row.id) {
            continue;
        }
        let importance = match row.property.as_str() {
            "owner_question" if row.new_value.as_deref() == Some("needed") => ActivityImportance::Key,
            "owner_question" if row.new_value.as_deref() == Some("answered") => ActivityImportance::Normal,
            "review_batch" if row.new_value.as_deref() == Some("failed") => ActivityImportance::Key,
            "required_ci_failure" => ActivityImportance::Key,
            "review_batch" => ActivityImportance::Normal,
            _ => continue,
        };
        let Some(event) = build_audit_event(row, root_short_id, root_pr_url, &root.kind) else {
            continue;
        };
        events.push(wrap(event, row.id, importance, root, product));
    }
}

fn append_failure_events(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    tasks: &HashMap<&str, &HistoryTaskRecord>,
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
) {
    let operation_rows: HashMap<&str, Vec<&HistoryAuditRow>> = rows
        .iter()
        .copied()
        .filter(|row| row.operation_id.is_some())
        .fold(HashMap::new(), |mut map, row| {
            map.entry(row.operation_id.as_deref().unwrap()).or_default().push(row);
            map
        });
    let root_statuses = status_rows(rows, &root.id);
    let mut anchor: Option<i64> = None;
    for row in rows {
        if is_progress(row) || (row.work_item_id == root.id && is_real_resume(row, &root_statuses)) {
            anchor = None;
            continue;
        }
        let signal = failure_signal(row, &operation_rows);
        let Some(signal) = signal else {
            continue;
        };
        if anchor.is_some() {
            continue;
        }
        anchor = Some(row.id);
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        let is_revision = row.work_item_id != root.id;
        let title = match (signal, is_revision) {
            (FailureSignal::Work, false) => "Work failed",
            (FailureSignal::Start, false) => "Work could not start",
            (FailureSignal::Work, true) => "Revision failed",
            (FailureSignal::Start, true) => "Revision could not start",
        };
        let (epoch, rfc, _) = row_time(row);
        let mut metadata = base_metadata(row);
        let detail = row.failure_error.clone().or_else(|| row.detail.clone()).or_else(|| {
            row.operation_id.as_deref().and_then(|operation| {
                operation_rows
                    .get(operation)
                    .and_then(|rows| rows.iter().find_map(|candidate| candidate.failure_error.clone()))
            })
        });
        metadata.insert(
            "failure_kind".into(),
            json!(match signal {
                FailureSignal::Work => "worker_failed",
                FailureSignal::Start => "dispatch_failed",
            }),
        );
        let mut links = Vec::new();
        if is_revision {
            let label = tasks
                .get(row.work_item_id.as_str())
                .map(|task| task.name.clone())
                .unwrap_or_else(|| "Revision".to_owned());
            links.push(WorkItemHistoryLink {
                kind: WorkItemHistoryLinkKind::WorkItem,
                label,
                target: row.work_item_id.clone(),
            });
        }
        let event = WorkItemHistoryEvent::builder()
            .id(format!("audit:{}", row.id))
            .work_item_id(&root.id)
            .kind(WorkItemHistoryEventKind::WorkItemFailed)
            .actor(&row.actor)
            .title(title)
            .maybe_detail(detail)
            .links(links)
            .metadata(metadata)
            .maybe_occurred_at_epoch_s(epoch)
            .maybe_occurred_at_rfc3339(rfc)
            .build();
        events.push(wrap(event, row.id, ActivityImportance::Key, root, product));
    }
}

#[derive(Clone, Copy)]
enum FailureSignal {
    Work,
    Start,
}

/// A deliberate park is a person choosing to wait, not work that could not
/// start. Review-guide and review-run start failures are stamped on the owning
/// item even though the item's own work did not fail to start.
fn is_dispatch_failure(
    reason: &str,
    row: &HistoryAuditRow,
    operation_rows: &HashMap<&str, Vec<&HistoryAuditRow>>,
) -> bool {
    if reason.is_empty() || reason == "deliberate_park" {
        return false;
    }
    if matches!(
        row.basis.as_str(),
        GUIDE_DISPATCH_FAILED_BASIS | PR_REVIEW_DISPATCH_FAILED_BASIS
    ) {
        return false;
    }
    // Older ledger rows before `pr_review_dispatch_failed` can still be
    // identified by the same operation moving/keeping the item `in_review`.
    if let Some(op_rows) = row.operation_id.as_deref().and_then(|id| operation_rows.get(id))
        && op_rows
            .iter()
            .any(|candidate| candidate.property == "status" && candidate.new_value.as_deref() == Some("in_review"))
    {
        return false;
    }
    true
}

fn is_progress(row: &HistoryAuditRow) -> bool {
    match row.property.as_str() {
        "status" => matches!(row.new_value.as_deref(), Some("in_review" | "done" | "archived")),
        "pr_url" => {
            row.old_value.as_deref().is_none_or(str::is_empty)
                && row.new_value.as_deref().is_some_and(|new| !new.is_empty())
        }
        "pr_draft_published" => true,
        "merge_intent" => {
            let payload = merge_payload(row);
            matches!(payload.get("event").and_then(Value::as_str), Some("merged"))
                || (payload.get("event").and_then(Value::as_str) == Some("historical_state")
                    && payload.get("status").and_then(Value::as_str) == Some("merged"))
        }
        _ => false,
    }
}

fn failure_signal(
    row: &HistoryAuditRow,
    operation_rows: &HashMap<&str, Vec<&HistoryAuditRow>>,
) -> Option<FailureSignal> {
    match row.property.as_str() {
        "blocked_reason" if row.new_value.as_deref() == Some("worker_failed") => Some(FailureSignal::Work),
        "dispatch_failed_reason"
            if row
                .new_value
                .as_deref()
                .is_some_and(|reason| is_dispatch_failure(reason, row, operation_rows)) =>
        {
            Some(FailureSignal::Start)
        }
        "status" if row.new_value.as_deref() == Some("blocked") => {
            let operation = row.operation_id.as_deref().and_then(|id| operation_rows.get(id))?;
            operation
                .iter()
                .any(|candidate| {
                    candidate.property == "blocked_reason" && candidate.new_value.as_deref() == Some("worker_failed")
                })
                .then_some(FailureSignal::Work)
        }
        "status" if row.new_value.as_deref() == Some("todo") => {
            let operation = row.operation_id.as_deref().and_then(|id| operation_rows.get(id))?;
            operation
                .iter()
                .any(|candidate| {
                    candidate.property == "dispatch_failed_reason"
                        && candidate
                            .new_value
                            .as_deref()
                            .is_some_and(|reason| is_dispatch_failure(reason, candidate, operation_rows))
                })
                .then_some(FailureSignal::Start)
        }
        _ => None,
    }
}

fn append_lifecycle_events(
    events: &mut Vec<ActivityEvent>,
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    product: &ActivityProduct,
    scan_lo: i64,
    scan_hi: i64,
    suppress_archive_row_ids: &HashSet<i64>,
) {
    let latest_archive_id = crate::latest_archive_row_id(rows.iter().copied(), &root.id);
    for row in rows {
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        if suppress_archive_row_ids.contains(&row.id)
            || (question_card_kind(root).is_some()
                && is_archive_transition(row)
                && archive_cause_is_question_resolution(row))
        {
            continue;
        }
        if !matches!(row.property.as_str(), "status" | "deleted_at") {
            continue;
        }
        let Some(mut event) = build_audit_event(row, root.short_id, root.pr_url.as_deref(), &root.kind) else {
            continue;
        };
        if !matches!(
            event.kind,
            WorkItemHistoryEventKind::WorkItemArchived
                | WorkItemHistoryEventKind::WorkItemDeleted
                | WorkItemHistoryEventKind::WorkItemRestored
        ) {
            continue;
        }
        crate::apply_latest_archived_reason(&mut event, row, latest_archive_id, root);
        events.push(wrap(event, row.id, ActivityImportance::Normal, root, product));
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum QuestionCardKind {
    ScopeGate,
    MergeDecision,
}

#[derive(Default)]
struct QuestionCardActivity {
    resolution_events: Vec<(i64, WorkItemHistoryEvent)>,
    handled_row_ids: HashSet<i64>,
    suppress_archive_row_ids: HashSet<i64>,
}

fn question_card_kind(task: &HistoryTaskRecord) -> Option<QuestionCardKind> {
    if task.created_via.starts_with(QUESTION_CARD_SCOPE_GATE_PREFIX) {
        Some(QuestionCardKind::ScopeGate)
    } else if task.created_via.starts_with(QUESTION_CARD_MERGE_DECISION_PREFIX) {
        Some(QuestionCardKind::MergeDecision)
    } else {
        None
    }
}

fn question_card_activity(
    root: &HistoryTaskRecord,
    rows: &[&HistoryAuditRow],
    all_questions: &[HistoryOperatorQuestionRecord],
    tasks: &HashMap<&str, &HistoryTaskRecord>,
) -> QuestionCardActivity {
    let Some(card_kind) = question_card_kind(root) else {
        return QuestionCardActivity::default();
    };
    let questions: Vec<&HistoryOperatorQuestionRecord> = all_questions
        .iter()
        .filter(|question| question.work_item_id == root.id)
        .collect();
    let archive_rows: Vec<&HistoryAuditRow> = rows
        .iter()
        .copied()
        .filter(|row| row.work_item_id == root.id && is_archive_transition(row))
        .collect();
    let mut activity = QuestionCardActivity::default();
    let mut used_row_ids: HashSet<i64> = HashSet::new();
    for question in &questions {
        let Some(row) = find_question_resolution_row(question, rows, &archive_rows, &used_row_ids) else {
            continue;
        };
        used_row_ids.insert(row.id);
        activity.handled_row_ids.insert(row.id);
        if is_archive_transition(row) {
            activity.suppress_archive_row_ids.insert(row.id);
        }
        if let Some(event) = build_question_resolution_event(root, card_kind, row, question, tasks) {
            activity.resolution_events.push((row.id, event));
        }
    }
    for row in &archive_rows {
        if activity.suppress_archive_row_ids.contains(&row.id) {
            continue;
        }
        let cause_says_question = archive_cause_is_question_resolution(row);
        let time_matches_question = questions.iter().any(|question| {
            legacy_question_archive(question, rows, &archive_rows).is_some_and(|archive| archive.id == row.id)
        });
        if cause_says_question || time_matches_question {
            activity.suppress_archive_row_ids.insert(row.id);
        }
    }
    activity
}

fn is_archive_transition(row: &HistoryAuditRow) -> bool {
    row.property == "status"
        && row.new_value.as_deref() == Some("archived")
        && row.old_value.as_deref() != Some("archived")
}

fn archive_cause_is_question_resolution(row: &HistoryAuditRow) -> bool {
    let cause = row
        .reason_code
        .as_deref()
        .map(str::trim)
        .filter(|cause| !cause.is_empty())
        .unwrap_or(row.basis.as_str());
    [
        QUESTION_CARD_ARCHIVE_ANSWERED_CAUSE,
        QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE,
        QUESTION_CARD_ARCHIVE_RETIRED_CAUSE,
        QUESTION_CARD_ARCHIVE_SUPERSEDED_CAUSE,
    ]
    .iter()
    .any(|base| cause == *base || cause.strip_prefix(base).is_some_and(|rest| rest.starts_with(' ')))
}

fn question_resolved_at(question: &HistoryOperatorQuestionRecord) -> Option<&str> {
    match question.status.as_str() {
        "answered" => question.answered_at.as_deref(),
        "withdrawn" => question.withdrawn_at.as_deref(),
        _ => None,
    }
}

fn timestamps_equal(left: &str, right: &str) -> bool {
    if left.trim() == right.trim() && !left.trim().is_empty() {
        return true;
    }
    match (crate::parse_timestamp(left), crate::parse_timestamp(right)) {
        (Some(left), Some(right)) => left.epoch_s == right.epoch_s,
        _ => false,
    }
}

fn row_detail_field(row: &HistoryAuditRow, key: &str) -> Option<String> {
    let detail: Value = serde_json::from_str(row.detail.as_deref()?).ok()?;
    detail.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn audit_row_question_id(row: &HistoryAuditRow) -> Option<String> {
    row_detail_field(row, "question_id")
}

fn find_question_resolution_row<'a>(
    question: &HistoryOperatorQuestionRecord,
    rows: &[&'a HistoryAuditRow],
    archive_rows: &[&'a HistoryAuditRow],
    used_row_ids: &HashSet<i64>,
) -> Option<&'a HistoryAuditRow> {
    let resolved_at = question_resolved_at(question);
    let mut direct: Vec<&HistoryAuditRow> = match question.status.as_str() {
        "answered" => rows
            .iter()
            .copied()
            .filter(|row| {
                row.work_item_id == question.work_item_id
                    && row.property == "owner_question"
                    && row.new_value.as_deref() == Some("answered")
                    && audit_row_question_id(row).as_deref() == Some(question.id.as_str())
            })
            .collect(),
        "withdrawn" => rows
            .iter()
            .copied()
            .filter(|row| {
                row.work_item_id == question.work_item_id
                    && row.property == "owner_question"
                    && row.new_value.as_deref() == Some("closed")
                    && audit_row_question_id(row).as_deref() == Some(question.id.as_str())
                    && row_detail_field(row, "status").as_deref() == Some("withdrawn")
            })
            .collect(),
        _ => return None,
    };
    if let Some(row) = pick_question_row(&mut direct, resolved_at) {
        return Some(row);
    }
    let mut archives: Vec<&HistoryAuditRow> = archive_rows
        .iter()
        .copied()
        .filter(|row| !used_row_ids.contains(&row.id))
        .filter(|row| {
            archive_cause_is_question_resolution(row)
                || legacy_question_archive(question, rows, archive_rows).is_some_and(|archive| archive.id == row.id)
        })
        .collect();
    pick_question_row(&mut archives, resolved_at)
}

/// Old answer paths recorded caller provenance rather than a resolution cause.
/// Allow five minutes for processing (including a GitHub check), but only use
/// the first archive and never cross a restore into a later archive lifecycle.
fn legacy_question_archive<'a>(
    question: &HistoryOperatorQuestionRecord,
    rows: &[&HistoryAuditRow],
    archives: &[&'a HistoryAuditRow],
) -> Option<&'a HistoryAuditRow> {
    let resolved = crate::parse_timestamp(question_resolved_at(question)?)?.epoch_s;
    let archive = archives
        .iter()
        .copied()
        .filter(|row| {
            crate::parse_timestamp(&row.changed_at).is_some_and(|at| (0..=300).contains(&(at.epoch_s - resolved)))
        })
        .min_by_key(|row| row.id)?;
    let restored = rows.iter().any(|row| {
        row.work_item_id == question.work_item_id
            && row.id < archive.id
            && row.property == "status"
            && row.old_value.as_deref() == Some("archived")
            && row.new_value.as_deref() != Some("archived")
            && crate::parse_timestamp(&row.changed_at).is_some_and(|at| at.epoch_s >= resolved)
    });
    (!restored).then_some(archive)
}

fn pick_question_row<'a>(
    rows: &mut Vec<&'a HistoryAuditRow>,
    resolved_at: Option<&str>,
) -> Option<&'a HistoryAuditRow> {
    rows.sort_by_key(|row| row.id);
    if let Some(at) = resolved_at
        && let Some(row) = rows
            .iter()
            .copied()
            .rev()
            .find(|row| timestamps_equal(at, &row.changed_at))
    {
        return Some(row);
    }
    rows.last().copied()
}

fn build_question_resolution_event(
    root: &HistoryTaskRecord,
    card_kind: QuestionCardKind,
    row: &HistoryAuditRow,
    question: &HistoryOperatorQuestionRecord,
    tasks: &HashMap<&str, &HistoryTaskRecord>,
) -> Option<WorkItemHistoryEvent> {
    let parsed: Option<OperatorQuestion> = serde_json::from_str(&question.question_json).ok();
    let answer: Option<OperatorAnswer> = question
        .answer_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());
    let subject = parsed.as_ref().and_then(|parsed| match &parsed.answer_type {
        OperatorAnswerType::PerItemChoice { subject, .. } => subject.clone(),
        _ => None,
    });
    let owner_id = subject
        .as_ref()
        .and_then(|subject| subject.work_item_id.clone())
        .or_else(|| question_card_owner_id(&root.created_via).map(str::to_owned));
    let owner_task = owner_id.as_deref().and_then(|id| tasks.get(id).copied());
    let pr_url = subject
        .as_ref()
        .and_then(|subject| subject.pr_url.clone())
        .or_else(|| owner_task.and_then(|task| task.pr_url.clone()))
        .filter(|url| !url.trim().is_empty());
    let pr_number = subject
        .as_ref()
        .and_then(|subject| subject.pr_number)
        .filter(|number| *number > 0)
        .or_else(|| root.origin_pr_number.filter(|number| *number > 0))
        .or_else(|| {
            owner_task
                .and_then(|task| task.origin_pr_number)
                .filter(|number| *number > 0)
        });
    let work_item_name = subject
        .as_ref()
        .and_then(|subject| subject.work_item_name.clone())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| owner_task.map(|task| task.name.clone()))
        .filter(|name| !name.trim().is_empty());
    let about = pr_number
        .map(|number| format!("PR #{number}"))
        .or_else(|| pr_url.as_deref().map(short_pr_label))
        .or_else(|| work_item_name.clone());
    let question_text = parsed
        .as_ref()
        .map(|parsed| parsed.text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .or_else(|| crate::extract_json_text(&question.question_json, &["question", "prompt", "title"]));

    let mut links = Vec::new();
    if let Some(url) = pr_url.as_deref() {
        links.push(pr_link(url));
    }
    if let Some(id) = owner_id.as_deref().filter(|id| *id != root.id) {
        links.push(WorkItemHistoryLink {
            kind: WorkItemHistoryLinkKind::WorkItem,
            label: work_item_name.clone().unwrap_or_else(|| id.to_owned()),
            target: id.to_owned(),
        });
    }

    let mut metadata = base_metadata(row);
    metadata.insert("question_id".into(), json!(question.id));
    metadata.insert(
        "card_kind".into(),
        json!(match card_kind {
            QuestionCardKind::ScopeGate => "scope_gate",
            QuestionCardKind::MergeDecision => "merge_decision",
        }),
    );
    if let Some(text) = question_text.as_deref() {
        metadata.insert("question".into(), json!(text));
    }
    if let Some(url) = pr_url.as_deref() {
        metadata.insert("pr_url".into(), json!(url));
    }
    if let Some(id) = owner_id.as_deref() {
        metadata.insert("work_item_id".into(), json!(id));
    }

    let (kind, title, detail, outcome, actor) = if question.status == "answered" {
        let decision = match (parsed.as_ref(), answer.as_ref()) {
            (Some(parsed), Some(answer)) => describe_question_answer(parsed, answer),
            _ => question
                .answer_json
                .as_deref()
                .and_then(|raw| crate::extract_json_text(raw, &["answer", "choice", "text", "value"]))
                .unwrap_or_else(|| "answered".to_owned()),
        };
        let actor = question
            .answered_by
            .clone()
            .filter(|actor| !actor.trim().is_empty())
            .unwrap_or_else(|| row.actor.clone());
        let title = match (actor == "human", about.as_deref()) {
            (true, Some(about)) => format!("You answered a question about {about}: {decision}"),
            (false, Some(about)) => format!("Answered a question about {about}: {decision}"),
            (true, None) => format!("You answered a question: {decision}"),
            (false, None) => format!("Answered a question: {decision}"),
        };
        let detail = match question_text.as_deref() {
            Some(text) => format!("Question: {text}\nAnswer: {decision}"),
            None => format!("Answer: {decision}"),
        };
        metadata.insert("answer".into(), json!(decision));
        if let Some(OperatorAnswer::PerItemChoice { choices }) = answer.as_ref() {
            metadata.insert("answers".into(), json!(choices));
        }
        (
            WorkItemHistoryEventKind::DecisionRecorded,
            title,
            detail,
            "answered",
            actor,
        )
    } else {
        let raw_reason = question
            .withdrawn_reason
            .clone()
            .filter(|reason| !reason.trim().is_empty())
            .unwrap_or_else(|| "no reason recorded".to_owned());
        let reason = if raw_reason.contains(char::is_whitespace) {
            raw_reason.trim().to_owned()
        } else {
            crate::humanize_code(&raw_reason)
        };
        let title = match about.as_deref() {
            Some(about) => format!("Question withdrawn about {about}: {reason}"),
            None => format!("Question withdrawn: {reason}"),
        };
        let detail = match question_text.as_deref() {
            Some(text) => format!("Question: {text}\nReason: {reason}"),
            None => format!("Reason: {reason}"),
        };
        metadata.insert("withdrawn_reason".into(), json!(raw_reason));
        (
            WorkItemHistoryEventKind::AttentionResolved,
            title,
            detail,
            "withdrawn",
            row.actor.clone(),
        )
    };

    let (epoch, rfc, _) = row_time(row);
    Some(
        WorkItemHistoryEvent::builder()
            .id(format!("audit:{}", row.id))
            .work_item_id(&root.id)
            .maybe_work_item_short_id(root.short_id)
            .kind(kind)
            .actor(actor)
            .title(title)
            .detail(detail)
            .outcome(outcome)
            .links(links)
            .metadata(metadata)
            .maybe_occurred_at_epoch_s(epoch)
            .maybe_occurred_at_rfc3339(rfc)
            .build(),
    )
}

fn describe_question_answer(question: &OperatorQuestion, answer: &OperatorAnswer) -> String {
    if let (OperatorAnswerType::PerItemChoice { choices, .. }, OperatorAnswer::PerItemChoice { choices: selected }) =
        (&question.answer_type, answer)
    {
        if selected.len() <= 1 {
            return selected
                .values()
                .next()
                .cloned()
                .unwrap_or_else(|| "no choice".to_owned());
        }
        let mut parts = Vec::new();
        for choice in choices {
            let count = selected.values().filter(|value| *value == choice).count();
            if count > 0 {
                parts.push(format!("{count} {}", question_choice_summary(choice)));
            }
        }
        let mut extra: BTreeMap<&str, usize> = BTreeMap::new();
        for value in selected.values() {
            if !choices.contains(value) {
                *extra.entry(value.as_str()).or_default() += 1;
            }
        }
        for (value, count) in extra {
            parts.push(format!("{count} {value}"));
        }
        if parts.is_empty() {
            "no choice".to_owned()
        } else {
            parts.join(", ")
        }
    } else {
        question.answer_type.describe_answer(answer)
    }
}

fn question_choice_summary(choice: &str) -> &str {
    match choice {
        SCOPE_GATE_CHOICE_IN_SCOPE => "added to a revision",
        SCOPE_GATE_CHOICE_OUT_OF_SCOPE => "dropped",
        SCOPE_GATE_CHOICE_FOLLOW_UP => "proposed as a follow-up",
        other => other,
    }
}
