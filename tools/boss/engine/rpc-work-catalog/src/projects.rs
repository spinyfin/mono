//! `FrontendRequest` handlers — project CRUD, ordering, and design docs.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use super::*;
use boss_protocol::BoardRefusalCode;

#[cfg(test)]
mod design_reader_tests;

pub async fn handle_list_projects(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListProjects { product_id, dep_filter } = req else {
        unreachable!()
    };
    {
        match work_db.list_projects(&product_id, dep_filter.as_ref()) {
            Ok(projects) => {
                send_response_with_revision(
                    &sink,
                    &request_id,
                    services.current_work_revision(),
                    FrontendEvent::ProjectsList { product_id, projects },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub async fn handle_create_project(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::CreateProject { input } = req else {
        unreachable!()
    };
    let provenance = services
        .clone()
        .resolve_write_basis(peer_pid, &session_id, &request_id, "rpc:create_project")
        .await;
    let actor = services.resolve_status_actor(peer_pid);
    match work_db.create_project_as_actor_with_provenance(input, actor, Some(&provenance)) {
        Ok(project) => {
            let item = WorkItem::Project(project);
            services.observe_rpc(peer_pid, &item, "project", true).await;
            let product_id = item.product_id().to_string();
            let revision = publish_work_invalidation(
                &services,
                &session_id,
                &request_id,
                vec![work_product_topic(&product_id)],
                "project_created",
                Some(product_id),
                vec![work_item_id(&item)],
            )
            .await;
            send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemCreated { item });
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub async fn handle_reorder_project_tasks(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ReorderProjectTasks {
        project_id,
        task_ids,
        moved_task_id,
    } = req
    else {
        unreachable!()
    };
    match work_db.get_work_item(&project_id) {
        Ok(project_item) => match work_db.reorder_project_tasks(&project_id, &task_ids) {
            Ok(()) => {
                let product_id = project_item.product_id().to_string();
                let revision = publish_work_invalidation(
                    &services,
                    &session_id,
                    &request_id,
                    vec![work_product_topic(&product_id)],
                    "project_tasks_reordered",
                    Some(product_id),
                    task_ids.clone(),
                )
                .await;
                send_response_with_revision(
                    &sink,
                    &request_id,
                    revision,
                    FrontendEvent::ProjectTasksReordered { project_id, task_ids },
                );
            }
            Err(err) => send_reorder_error(&sink, &request_id, moved_task_id.as_deref(), &err),
        },
        Err(err) => send_reorder_error(&sink, &request_id, moved_task_id.as_deref(), &err),
    }
}

/// Answer a failed reorder. A board Move Up/Down names the card it moved, so
/// its refusal is the structured `WorkItemRefused` shown on that card; any
/// other caller (the CLI) keeps the plain `WorkError` it matches on.
fn send_reorder_error(sink: &SessionSink, request_id: &str, moved_task_id: Option<&str>, err: &anyhow::Error) {
    let Some(moved_task_id) = moved_task_id else {
        send_work_error(sink, request_id, err);
        return;
    };
    // Only a request built from an out-of-date task list is worth retrying
    // (the app refetches on this refusal); anything else keeps the engine's text.
    let stale = err.downcast_ref::<boss_work_db::ReorderSetMismatch>().is_some();
    let message = if stale {
        "Couldn't move that task: the project's task list has changed since the board last loaded. The board is refreshing; try the move again.".to_owned()
    } else {
        format!("Couldn't move that task: {err:#}")
    };
    send_response(
        sink,
        request_id,
        FrontendEvent::WorkItemRefused {
            id: moved_task_id.to_owned(),
            code: BoardRefusalCode::ReorderRejected,
            message,
            suggested_action: None,
        },
    );
}

pub async fn handle_set_project_design_doc(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::SetProjectDesignDoc { input } = req else {
        unreachable!()
    };
    {
        match work_db.set_project_design_doc(input) {
            Ok(project) => {
                let item = WorkItem::Project(project);
                let product_id = item.product_id().to_string();
                let revision = publish_work_invalidation(
                    &services,
                    &session_id,
                    &request_id,
                    vec![work_product_topic(&product_id)],
                    "project_design_doc_set",
                    Some(product_id),
                    vec![work_item_id(&item)],
                )
                .await;
                send_response_with_revision(&sink, &request_id, revision, FrontendEvent::WorkItemUpdated { item });
            }
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
    }
}

pub async fn handle_resolve_project_design_doc(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ResolveProjectDesignDoc { project_id } = req else {
        unreachable!()
    };
    if services.design_doc_review_revision_enabled() {
        match work_db.resolve_project_design_doc_for_reader(&project_id) {
            // Non-GitHub pointers still use the existing optional workspace
            // fast path. GitHub documents never need a leased workspace.
            Ok(output)
                if matches!(
                    &output.state,
                    boss_protocol::ProjectDesignDocState::Resolved {
                        raw_content_url: None,
                        ..
                    }
                ) => {}
            Ok(output) => {
                send_response(&sink, &request_id, FrontendEvent::ProjectDesignDocResolved { output });
                return;
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
                return;
            }
        }
    }
    {
        // Build a (repo_remote_url -> workspace_path) lookup so the
        // resolver can hand the open dispatcher an absolute
        // workspace path for `$EDITOR` / renderer fast-path.
        // First-match wins when multiple workspaces lease the
        // same repo — any of them resolves the file equally well.
        let leased_repo_paths = match work_db.list_in_flight_repo_workspaces() {
            Ok(paths) => paths,
            Err(err) => {
                // The workspace map is only a fast path; resolved/broken state
                // and the web URL do not depend on it.
                tracing::warn!(error = %err, "design doc resolve: in-flight workspace lookup failed; resolving without it");
                Default::default()
            }
        };
        match work_db.resolve_project_design_doc(&project_id, |repo| leased_repo_paths.get(repo).cloned()) {
            Ok(output) => send_response(&sink, &request_id, FrontendEvent::ProjectDesignDocResolved { output }),
            Err(err) => send_work_error(&sink, &request_id, &err),
        }
    }
}
