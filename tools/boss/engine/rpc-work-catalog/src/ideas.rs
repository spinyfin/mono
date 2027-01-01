//! `FrontendRequest` handlers — idea CRUD and graduation.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. See [`super::Dispatch`] for the
//! per-request context every handler receives.
//!
//! Every mutating handler publishes on `work.product.<id>`: zero new
//! subscription machinery — ideas ride the same worktree invalidation
//! topic every other product-scoped entity uses.

use super::*;
use boss_work_db::WriteAttribution;

pub async fn handle_create_idea(ctx: Dispatch, req: rpc::CreateIdea) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let rpc::CreateIdea { input } = req;
    let product_id = input.product_id.clone();
    match work_db.create_idea(input) {
        Ok(idea) => {
            let revision = publish_work_invalidation(
                &services,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "idea_created",
                Some(product_id),
                vec![idea.id.clone()],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::IdeaCreated { idea });
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub async fn handle_list_ideas(ctx: Dispatch, req: rpc::ListIdeas) -> RpcResult<replies::IdeasList> {
    let rpc::ListIdeas { product_id, status } = req;
    let ideas = ctx.work_db.list_ideas(&product_id, status)?;
    Ok(replies::IdeasList { product_id, ideas })
}

pub async fn handle_get_idea(ctx: Dispatch, req: rpc::GetIdea) -> RpcResult<replies::IdeaResult> {
    let rpc::GetIdea { id } = req;
    let idea = ctx
        .work_db
        .get_idea(&id)?
        .ok_or_else(|| anyhow::anyhow!("unknown idea: {id}"))?;
    Ok(replies::IdeaResult { idea })
}

pub async fn handle_update_idea(ctx: Dispatch, req: rpc::UpdateIdea) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let rpc::UpdateIdea { id, patch } = req;
    match work_db.update_idea(&id, patch) {
        Ok(idea) => {
            let product_id = idea.product_id.clone();
            let revision = publish_work_invalidation(
                &services,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "idea_updated",
                Some(product_id),
                vec![idea.id.clone()],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::IdeaUpdated { idea });
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub async fn handle_delete_idea(ctx: Dispatch, req: rpc::DeleteIdea) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let rpc::DeleteIdea { id } = req;
    let product_id = match work_db.get_idea(&id) {
        Ok(Some(idea)) => idea.product_id,
        Ok(None) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::WorkError {
                    message: format!("unknown idea: {id}"),
                },
            );
            return;
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    match work_db.delete_idea(&id) {
        Ok(()) => {
            let revision = publish_work_invalidation(
                &services,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "idea_deleted",
                Some(product_id),
                vec![id.clone()],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::IdeaDeleted { idea_id: id });
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

pub async fn handle_graduate_idea(ctx: Dispatch, req: rpc::GraduateIdea) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::GraduateIdea {
        id,
        target,
        name,
        effort_level,
        reasoning,
    } = req;
    let provenance = services
        .clone()
        .resolve_write_basis(peer_pid, &session_id, &request_id, "rpc:graduate_idea")
        .await;
    let actor = services.resolve_status_actor(peer_pid);
    match work_db.graduate_idea_with_attribution(
        &id,
        target,
        name,
        effort_level,
        reasoning,
        WriteAttribution {
            actor,
            provenance: Some(&provenance),
        },
    ) {
        Ok((idea, chore, project)) => {
            let product_id = idea.product_id.clone();
            let mut item_ids = vec![idea.id.clone()];
            if let Some(graduated_to_id) = idea.graduated_to_id.clone() {
                item_ids.push(graduated_to_id);
            }
            let revision = publish_work_invalidation(
                &services,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "idea_graduated",
                Some(product_id),
                item_ids,
            )
            .await;
            send_response_with_revision(
                &sink,
                &request_id,
                revision,
                FrontendEvent::IdeaGraduated {
                    idea,
                    chore: chore.map(Box::new),
                    project: project.map(Box::new),
                },
            );
        }
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}
