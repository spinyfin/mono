//! Ticking a checklist item in a task description. The write lives in work-db,
//! and nothing here tells a running worker to read its task again.

use super::*;

pub(super) async fn handle(ctx: Dispatch, req: rpc::SetDescriptionChecklistItem) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let rpc::SetDescriptionChecklistItem {
        id,
        line,
        checked,
        seen_description,
    } = req;
    let result = async {
        anyhow::ensure!(
            server_state
                .feature_flags
                .is_enabled(&crate::flags::DESCRIPTION_CHECKLIST_TICKING),
            "Ticking checklist items is turned off."
        );
        let id = server_state.resolve_work_item_id(&id).await?;
        let changed = work_db.set_description_checklist_item(&id, line, checked, &seen_description)?;
        Ok::<_, anyhow::Error>((changed, work_db.get_work_item(&id)?))
    }
    .await;
    match result {
        Ok((false, item)) => send_response(&sink, &request_id, FrontendEvent::WorkItemUpdated { item }),
        Ok((true, item)) => {
            let product_id = item.product_id().to_owned();
            let revision = publish_runtime_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "work_item_updated",
                Some(product_id),
                vec![work_item_id(&item)],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemUpdated { item });
        }
        Err(error) => send_work_error(&sink, &request_id, format!("{error:#}")),
    }
}
