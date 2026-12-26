//! Cross-item Activity feed assembly.
//!
//! The feed is a projection of `task_status_audit`, not a second event store.
//! Selection, grouping, importance and wording live here; the per-item history
//! builder supplies the shared row wording (`build_audit_event`) and the
//! created-event wording (`build_created_event`), so the two surfaces cannot
//! drift.

use std::collections::{BTreeMap, HashMap, HashSet};

use boss_engine_storage_values::work_item_history::{ActivityFeedSnapshot, HistoryAuditRow, HistoryTaskRecord};
use boss_protocol::{
    ActivityCursor, ActivityEvent, ActivityFeed, ActivityFeedQuery, ActivityImportance, ActivityProduct,
    WorkItemHistoryEvent, WorkItemHistoryEventKind, WorkItemHistoryLink, WorkItemHistoryLinkKind,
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

        if !root_is_revision {
            append_created(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_started_resumed(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_pr_events(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_merge_events(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
            append_lifecycle_events(&mut events, root, &root_rows, &product, scan_lo, scan_hi);
        }
        append_activity_rows(&mut events, root, &rows, &product, scan_lo, scan_hi);
        append_failure_events(&mut events, root, &rows, &tasks, &product, scan_lo, scan_hi);
    }

    events.retain(|event| {
        query
            .product_id
            .as_deref()
            .is_none_or(|product_id| event.product.id == product_id)
            && (query.kinds.is_empty() || query.kinds.contains(&event.event.kind))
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
        if link.kind == WorkItemHistoryLinkKind::PullRequest && !root.name.is_empty() {
            link.label = root.name.clone();
        }
    }
    ensure_root_link(&mut event, root);
    ActivityEvent {
        event,
        ledger_id,
        importance,
        product: product.clone(),
    }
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
    event.actor = Some(row.actor.clone());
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
        let title = if kind == WorkItemHistoryEventKind::WorkItemStarted {
            "Started work"
        } else {
            "Resumed work"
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
            .title(title)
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
        let Some(mut event) = build_audit_event(row, root.short_id, root.pr_url.as_deref()) else {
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

fn is_generic_dequeue_reason(reason: &str) -> bool {
    reason.is_empty() || reason == "dequeued"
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
            .filter_map(|row| build_audit_event(row, root.short_id, root.pr_url.as_deref()))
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
        if event.kind != WorkItemHistoryEventKind::PrMerged {
            continue;
        }
        let Some(ledger_id) = event.metadata.get("audit_id").and_then(Value::as_i64) else {
            continue;
        };
        if ledger_id < scan_lo || ledger_id > scan_hi {
            continue;
        }
        event.id = format!("audit:{ledger_id}");
        events.push(wrap(event, ledger_id, ActivityImportance::Key, root, product));
    }

    let mut accepted_seen: HashSet<String> = HashSet::new();
    let mut cleared_seen: HashSet<String> = HashSet::new();
    // Deduplicate the two trigger rows emitted for one removal by (pr, head)
    // within the current merge request, preferring a specific reason over the
    // generic `dequeued`. Cleared when a new `accepted` request starts for that PR.
    let mut dequeued_by_pr_head: HashMap<(String, String), &HistoryAuditRow> = HashMap::new();
    let mut dequeued_emitted: Vec<&HistoryAuditRow> = Vec::new();

    for row in &merge_rows {
        let payload = merge_payload(row);
        let event_name = payload.get("event").and_then(Value::as_str).unwrap_or("unknown");
        let status = payload.get("status").and_then(Value::as_str);
        let pr = payload.get("pr_url").and_then(Value::as_str).or(root.pr_url.as_deref());
        let pr_key = pr.unwrap_or_default().to_owned();
        let reason = row.reason_code.as_deref().unwrap_or_default();
        if event_name == "merged" || (event_name == "historical_state" && status == Some("merged")) {
            continue;
        }
        match event_name {
            "accepted" | "historical_state" if status != Some("merged") => {
                if event_name == "historical_state" && status != Some("active") && status != Some("requested") {
                    continue;
                }
                let keys: Vec<(String, String)> = dequeued_by_pr_head
                    .keys()
                    .filter(|(p, _)| *p == pr_key)
                    .cloned()
                    .collect();
                for key in keys {
                    if let Some(prev) = dequeued_by_pr_head.remove(&key) {
                        dequeued_emitted.push(prev);
                    }
                }
                let key = payload
                    .get("intent_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("row:{}", row.id));
                if !accepted_seen.insert(key) || row.id < scan_lo || row.id > scan_hi {
                    continue;
                }
                let Some(event) = build_audit_event(row, root.short_id, root.pr_url.as_deref()) else {
                    continue;
                };
                events.push(wrap(event, row.id, ActivityImportance::Normal, root, product));
            }
            "cleared" => {
                if matches!(reason, "new_request" | "superseded") {
                    continue;
                }
                let key = payload
                    .get("intent_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("row:{}", row.id));
                if !cleared_seen.insert(key) || row.id < scan_lo || row.id > scan_hi {
                    continue;
                }
                let Some(event) = build_audit_event(row, root.short_id, root.pr_url.as_deref()) else {
                    continue;
                };
                events.push(wrap(event, row.id, ActivityImportance::Key, root, product));
            }
            "dequeued" => {
                let head = payload
                    .get("head_sha")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let key = (pr_key, head);
                match dequeued_by_pr_head.get(&key).copied() {
                    Some(existing) => {
                        let existing_reason = existing.reason_code.as_deref().unwrap_or_default();
                        if is_generic_dequeue_reason(existing_reason) && !is_generic_dequeue_reason(reason) {
                            dequeued_by_pr_head.insert(key, row);
                        }
                    }
                    None => {
                        dequeued_by_pr_head.insert(key, row);
                    }
                }
            }
            _ => {}
        }
    }
    for (_, row) in dequeued_by_pr_head {
        dequeued_emitted.push(row);
    }
    for row in dequeued_emitted {
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        let Some(event) = build_audit_event(row, root.short_id, root.pr_url.as_deref()) else {
            continue;
        };
        events.push(wrap(event, row.id, ActivityImportance::Normal, root, product));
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
) {
    let root_short_id = root.short_id;
    let root_pr_url = root.pr_url.as_deref();
    for row in rows {
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        let importance = match row.property.as_str() {
            "owner_question" if row.new_value.as_deref() == Some("needed") => ActivityImportance::Key,
            "review_batch" if row.new_value.as_deref() == Some("failed") => ActivityImportance::Key,
            "required_ci_failure" => ActivityImportance::Key,
            "review_batch" | "owner_question" => ActivityImportance::Normal,
            _ => continue,
        };
        let Some(event) = build_audit_event(row, root_short_id, root_pr_url) else {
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

/// Audit basis for review-guide start failures stamped without moving the item.
const GUIDE_DISPATCH_FAILED_BASIS: &str = "stamp_dispatch_failed_preserving_status";
/// Audit basis for `pr_review` start failures stamped on a PR-bound item.
const PR_REVIEW_DISPATCH_FAILED_BASIS: &str = "pr_review_dispatch_failed";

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
) {
    let latest_archive_id = rows
        .iter()
        .filter(|row| {
            row.property == "status"
                && row.new_value.as_deref() == Some("archived")
                && row.old_value.as_deref() != Some("archived")
        })
        .map(|row| row.id)
        .max();
    for row in rows {
        if row.id < scan_lo || row.id > scan_hi {
            continue;
        }
        if !matches!(row.property.as_str(), "status" | "deleted_at") {
            continue;
        }
        let Some(mut event) = build_audit_event(row, root.short_id, root.pr_url.as_deref()) else {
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
        if event.kind == WorkItemHistoryEventKind::WorkItemArchived
            && Some(row.id) == latest_archive_id
            && root.archived_reason.is_some()
        {
            event.detail = root.archived_reason.clone();
        }
        events.push(wrap(event, row.id, ActivityImportance::Normal, root, product));
    }
}
