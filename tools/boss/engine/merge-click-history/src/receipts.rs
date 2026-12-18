//! The engine's own `requested` merge receipts, read from the merge
//! lifecycle ledger (`merge_intent` rows of the task field audit).

use boss_protocol::{MergeEngineRequest, TaskFieldAuditRow};
use serde::Deserialize;

#[derive(Deserialize)]
struct MergeIntentValue {
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    head_sha: Option<String>,
    #[serde(default)]
    surface: Option<String>,
}

/// Every `requested` receipt among `rows` (the audit rows of
/// `work_item_id`), oldest first. The request id is the frontend request id
/// the engine wrote into the row's basis as `request=<id>`.
pub fn engine_requests_from_audit(work_item_id: &str, rows: &[TaskFieldAuditRow]) -> Vec<MergeEngineRequest> {
    let mut requests: Vec<MergeEngineRequest> = rows
        .iter()
        .filter(|row| row.property == "merge_intent")
        .filter_map(|row| {
            let value: MergeIntentValue = serde_json::from_str(row.new_value.as_deref()?).ok()?;
            if value.event.as_deref() != Some("requested") {
                return None;
            }
            let secs: i64 = row.changed_at.trim().parse().ok()?;
            Some(
                MergeEngineRequest::builder()
                    .received_at_epoch_ms(secs.saturating_mul(1000))
                    .work_item_id(work_item_id)
                    .surface(value.surface.unwrap_or_else(|| "unknown".to_owned()))
                    .maybe_request_id(request_id_from_basis(&row.basis))
                    .maybe_head_sha(value.head_sha)
                    .build(),
            )
        })
        .collect();
    requests.sort_by_key(|request| request.received_at_epoch_ms);
    requests
}

fn request_id_from_basis(basis: &str) -> Option<String> {
    basis
        .split_whitespace()
        .find_map(|part| part.strip_prefix("request="))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}
