//! The task-show projection of the durable merge lifecycle ledger.
use boss_protocol::{Task, TaskFieldAuditRow};
use serde_json::{Value, json};

/// Ledger and intent times are stored as Unix epoch seconds; output is ISO-8601 UTC.
fn iso8601(stored: &str) -> String {
    stored
        .parse::<i64>()
        .map(boss_engine_utils::iso8601::format_epoch_iso8601)
        .unwrap_or_else(|_| stored.to_owned())
}

pub(crate) fn history(rows: &[TaskFieldAuditRow]) -> Vec<Value> {
    rows.iter()
        .filter(|row| row.property == "merge_intent")
        .filter_map(|row| {
            let mut event: Value = serde_json::from_str(row.new_value.as_deref()?).ok()?;
            event["timestamp"] = json!(iso8601(&row.changed_at));
            event["actor"] = json!(row.actor);
            event["code_path"] = json!(row.basis);
            event["reason"] = json!(row.reason_code);
            event["detail"] = json!(row.detail);
            event["age_is_lower_bound"] = json!(row.age_is_lower_bound);
            Some(event)
        })
        .collect()
}

pub(crate) fn state(task: &Task, history: &[Value]) -> Value {
    let active = task.merge_intent.as_ref().filter(|intent| intent.is_active());
    let waiting_on = active.and_then(|intent| {
        if let Some(reason) = &intent.reason {
            return Some(reason.clone());
        }
        match task.merge_queue_state.as_deref() {
            Some("queued") => return Some("waiting_for_queue".into()),
            Some("resolving_conflicts") => return Some("waiting_for_conflict_resolution".into()),
            _ => {}
        }
        history.iter().rev().find_map(|event| match event["event"].as_str()? {
            "deferred" => event["reason"].as_str().map(str::to_owned),
            "enqueued" => Some("waiting_for_queue".into()),
            "accepted" => Some("waiting_for_engine".into()),
            _ => None,
        })
    });
    json!({
        "state": if active.is_some() { "pending" } else { "none" },
        "since": active.map(|intent| iso8601(&intent.requested_at)),
        "waiting_on": waiting_on,
    })
}

pub(crate) fn print(history: &[Value]) {
    if history.is_empty() {
        return;
    }
    println!("Merge intent history (latest 8 of {}):", history.len());
    for event in history.iter().skip(history.len().saturating_sub(8)) {
        let text = |key: &str| event[key].as_str().unwrap_or("unknown");
        println!(
            "  {}  {}  {}  [{} / {}] head={}",
            text("timestamp"),
            text("event"),
            text("reason"),
            text("actor"),
            text("surface"),
            text("head_sha")
        );
        if let Some(detail) = event["detail"].as_str() {
            println!("    {detail}");
        }
    }
}
