//! Ticking a checklist item in a task description. The write lives in work-db,
//! and nothing here tells a running worker to read its task again.

use super::*;

pub(super) enum SetChecklistError {
    Disabled,
    Failed(anyhow::Error),
}

/// Shared handler path for ticking or unticking one task-list item from either
/// the local Unix socket or phone `BoardService.SetDescriptionChecklistItem`.
/// Returns `(Some(revision), item)` when the description changed and an
/// invalidation was published, or `(None, item)` when it was already in the
/// wanted state.
pub(super) async fn set_item(
    server_state: &ServerState,
    work_db: &WorkDb,
    session_id: &str,
    request_id: &str,
    req: rpc::SetDescriptionChecklistItem,
) -> Result<(Option<u64>, boss_protocol::WorkItem), SetChecklistError> {
    if !server_state
        .feature_flags
        .is_enabled(&crate::flags::DESCRIPTION_CHECKLIST_TICKING)
    {
        return Err(SetChecklistError::Disabled);
    }
    let rpc::SetDescriptionChecklistItem {
        id,
        line,
        checked,
        seen_description,
    } = req;
    let result = async {
        let id = server_state.resolve_work_item_id(&id).await?;
        let changed = work_db.set_description_checklist_item(&id, line, checked, &seen_description)?;
        Ok::<_, anyhow::Error>((changed, work_db.get_work_item(&id)?))
    }
    .await;
    let (changed, item) = result.map_err(SetChecklistError::Failed)?;
    if !changed {
        return Ok((None, item));
    }
    let product_id = item.product_id().to_owned();
    let revision = publish_runtime_work_invalidation(
        server_state,
        session_id,
        request_id,
        vec![work_product_topic(&product_id)],
        "work_item_updated",
        Some(product_id),
        vec![work_item_id(&item)],
    )
    .await;
    Ok((Some(revision), item))
}

pub(super) async fn handle(ctx: Dispatch, req: rpc::SetDescriptionChecklistItem) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    match set_item(&server_state, &work_db, &session_id, &request_id, req).await {
        Ok((None, item)) => send_response(&sink, &request_id, FrontendEvent::WorkItemUpdated { item }),
        Ok((Some(revision), item)) => {
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemUpdated { item });
        }
        Err(SetChecklistError::Disabled) => {
            send_work_error(&sink, &request_id, "Ticking checklist items is turned off.");
        }
        Err(SetChecklistError::Failed(error)) => send_work_error(&sink, &request_id, format!("{error:#}")),
    }
}
