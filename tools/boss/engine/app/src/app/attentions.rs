//! `FrontendRequest` handlers — attention items and groups.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use super::*;

use boss_protocol::WorkAttentionItem;

pub(super) async fn handle_create_attention_item(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::CreateAttentionItem { input } = req else {
        unreachable!()
    };
    {
        match work_db.create_attention_item(input) {
            Ok(item) => {
                send_response(&sink, &request_id, FrontendEvent::AttentionItemCreated { item });
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_list_attention_items(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListAttentionItems { execution_id } = req else {
        unreachable!()
    };
    {
        match work_db.list_attention_items(&execution_id) {
            Ok(items) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::AttentionItemsList { execution_id, items },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_get_attention_item(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetAttentionItem { id } = req else {
        unreachable!()
    };
    match work_db.get_attention_item(&id) {
        Ok(item) => {
            send_response(&sink, &request_id, FrontendEvent::AttentionItemResult { item });
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_list_attention_items_for_work_item(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListAttentionItemsForWorkItem { work_item_id } = req else {
        unreachable!()
    };
    let work_item_id = match server_state.resolve_work_item_id_with_db(&work_db, &work_item_id).await {
        Ok(id) => id,
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
            return;
        }
    };
    {
        match work_db.list_attention_items_for_work_item(&work_item_id) {
            Ok(items) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::AttentionItemsForWorkItemList { work_item_id, items },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

/// Accept an open `deferred_scope` attention item without producing a
/// followup task. See [`boss_work_db::WorkDb::resolve_deferred_scope_attention`]
/// for the validation rules (must be kind `deferred_scope`, must be open).
pub(super) async fn handle_accept_deferred_scope_attention(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::AcceptDeferredScopeAttention { id } = req else {
        unreachable!()
    };
    match work_db.resolve_deferred_scope_attention(&id) {
        Ok(item) => {
            if let Some(product_id) = deferred_scope_item_product_id(&work_db, &item) {
                server_state
                    .publisher
                    .publish_frontend_event_on_product(
                        &product_id,
                        FrontendEvent::AttentionItemUpdated { item: item.clone() },
                    )
                    .await;
            }
            send_response(&sink, &request_id, FrontendEvent::AttentionItemUpdated { item });
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

/// File a followup task from an open `deferred_scope` attention item and
/// flip it to `converted`. See
/// [`boss_work_db::WorkDb::create_task_from_deferred_scope_attention`] for
/// how the new task's name/description/provenance are derived.
pub(super) async fn handle_create_task_from_deferred_scope_attention(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::CreateTaskFromDeferredScopeAttention { attention_id } = req else {
        unreachable!()
    };
    match work_db.create_task_from_deferred_scope_attention(&attention_id) {
        Ok((item, task)) => {
            server_state
                .publisher
                .publish_frontend_event_on_product(
                    &task.product_id,
                    FrontendEvent::AttentionItemConverted {
                        item: item.clone(),
                        task: Box::new(task.clone()),
                    },
                )
                .await;
            // Refresh the kanban so the new followup card appears without
            // a manual reload, mirroring `handle_action_attention_group`.
            publish_work_invalidation(
                &server_state,
                &session_id,
                &request_id,
                vec![work_product_topic(&task.product_id)],
                "deferred_scope_attention_converted",
                Some(task.product_id.clone()),
                vec![task.id.clone()],
            )
            .await;
            send_response(
                &sink,
                &request_id,
                FrontendEvent::AttentionItemConverted {
                    item,
                    task: Box::new(task),
                },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

/// List every open `deferred_scope` attention item across a product, each
/// paired with the id of the work item whose execution recorded it. Backs
/// the kanban review-lane card affordance (badge + popup).
pub(super) async fn handle_list_deferred_scope_attentions(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListDeferredScopeAttentions { product_id } = req else {
        unreachable!()
    };
    match work_db.list_open_deferred_scope_attentions_for_product(&product_id) {
        Ok(items) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::DeferredScopeAttentionsList { product_id, items },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

/// Resolve the owning product id for an execution-scoped attention item
/// (`deferred_scope` items carry only `execution_id`, never `work_item_id`
/// — see [`WorkAttentionItem::work_item_id`]) so
/// [`handle_accept_deferred_scope_attention`] can publish its live-update
/// on the right product topic. `None` if the execution or its work item
/// has since vanished; the RPC still replies to the direct caller either
/// way, it just skips the broadcast.
fn deferred_scope_item_product_id(work_db: &WorkDb, item: &WorkAttentionItem) -> Option<String> {
    let execution_id = item.execution_id.as_deref()?;
    let execution = work_db.get_execution(execution_id).ok()?;
    let work_item = work_db.get_work_item(&execution.work_item_id).ok()?;
    Some(work_item.product_id().to_owned())
}

/// The Notifications UI's merge-provenance affordance reads the
/// `attention_merges` ledger for one canonical `Attention` id, on demand.
/// Returns an empty list when no merges were recorded for that id.
pub(super) async fn handle_list_attention_merges(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListAttentionMerges { attention_id } = req else {
        unreachable!()
    };
    match work_db.list_attention_merges_for_canonical(&attention_id) {
        Ok(merges) => {
            send_response(
                &sink,
                &request_id,
                FrontendEvent::AttentionMergesList { attention_id, merges },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_list_attention_groups(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::ListAttentionGroups {
        product_id,
        project_id,
        task_id,
        kind,
        state,
    } = req
    else {
        unreachable!()
    };
    // `product_id` is always the canonical id the app's chooser reports
    // (see `FrontendRequest::ListAttentionGroups`), never a short id, so
    // it is left as-is. `project_id`/`task_id` are caller-supplied
    // association filters that a `T<n>`/`P<n>` short id can reach — the
    // DB filter below is an exact-match `association_task_id = ?`, so an
    // unresolved short id would silently match nothing rather than error.
    let project_id = match project_id {
        Some(id) => match server_state.resolve_work_item_id_with_db(&work_db, &id).await {
            Ok(id) => Some(id),
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
                return;
            }
        },
        None => None,
    };
    let task_id = match task_id {
        Some(id) => match server_state.resolve_work_item_id_with_db(&work_db, &id).await {
            Ok(id) => Some(id),
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
                return;
            }
        },
        None => None,
    };
    {
        let listed = work_db.list_attention_groups_with_members(
            &product_id,
            project_id.as_deref(),
            task_id.as_deref(),
            kind.as_deref(),
            state.as_deref(),
        );
        match listed {
            Ok((groups, members)) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::AttentionGroupsList {
                        product_id,
                        groups,
                        members,
                    },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_get_attention_group(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetAttentionGroup { id } = req else {
        unreachable!()
    };
    {
        let fetched = work_db.get_attention_group(&id).and_then(|group| {
            let members = work_db.list_attentions_for_group(&group.id)?;
            Ok((group, members))
        });
        match fetched {
            Ok((group, members)) => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::AttentionGroupResult { group, members },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_create_attention(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::CreateAttention { input } = req else {
        unreachable!()
    };
    {
        // Dedup gate (design: notification-dedup-scoring.md §6). With the flag
        // off (the default) this block is a no-op and behaviour is identical to
        // today's exact-match dedup inside create_attention. When the flag is
        // on, the LLM dedup decision will run here (before create_attention) and
        // may redirect to a canonical item instead — not yet implemented.
        if server_state.feature_flags.is_enabled("notification_dedup") {
            // Sub-flag: include non-terminal work items in the comparison set.
            let _include_work_items = server_state.feature_flags.is_enabled("notification_dedup_taxonomy");
            // Sub-flag: also evaluate sensibility (stale/moot/not-actionable).
            let _check_sensibility = server_state.feature_flags.is_enabled("notification_dedup_sensibility");
            // TODO(@brianduff,2026-12-31): build DedupInput, run decide_dedup, act on verdict.
        }
        match work_db.create_attention(*input) {
            Ok((attention, group)) => {
                // Live-update the Notifications window + doc viewer on
                // the owning product's work-tree topic.
                server_state
                    .publisher
                    .publish_frontend_event_on_product(
                        &group.product_id,
                        FrontendEvent::AttentionCreated {
                            attention: attention.clone(),
                            group: group.clone(),
                        },
                    )
                    .await;
                send_response(&sink, &request_id, FrontendEvent::AttentionCreated { attention, group });
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_answer_attention(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::AnswerAttention {
        id,
        answer,
        skip,
        dismiss,
    } = req
    else {
        unreachable!()
    };
    match work_db.answer_attention(&id, answer, skip, dismiss) {
        Ok(group) => {
            let members = work_db.list_attentions_for_group(&group.id).unwrap_or_default();

            // When the last open member is resolved,
            // auto-action (if any accepted) or auto-dismiss (all rejected)
            // so the group closes without a separate human gesture.
            if !members.is_empty() && members.iter().all(|m| m.answer_state != "open") {
                if members.iter().any(|m| m.answer_state == "answered") {
                    match work_db.action_attention_group(
                        &group.id,
                        false,
                        &Default::default(),
                        server_state.pr_state_checker.as_ref(),
                    ) {
                        Ok(ActionedAttentionGroup {
                            group: actioned_group,
                            produced_work_item_ids,
                        }) => {
                            let actioned_members = work_db
                                .list_attentions_for_group(&actioned_group.id)
                                .unwrap_or_default();
                            server_state
                                .publisher
                                .publish_frontend_event_on_product(
                                    &actioned_group.product_id,
                                    FrontendEvent::AttentionGroupActioned {
                                        group: actioned_group.clone(),
                                        members: actioned_members.clone(),
                                    },
                                )
                                .await;
                            if !produced_work_item_ids.is_empty() {
                                publish_work_invalidation(
                                    &server_state,
                                    &session_id,
                                    &request_id,
                                    vec![work_product_topic(&actioned_group.product_id)],
                                    "attention_group_actioned",
                                    Some(actioned_group.product_id.clone()),
                                    produced_work_item_ids,
                                )
                                .await;
                            }
                            send_response(
                                &sink,
                                &request_id,
                                FrontendEvent::AttentionGroupActioned {
                                    group: actioned_group,
                                    members: actioned_members,
                                },
                            );
                            return;
                        }
                        Err(err) => {
                            tracing::warn!(
                                group_id = %group.id,
                                "auto-action of fully-resolved attention group failed: {err}"
                            );
                        }
                    }
                } else {
                    // All followups rejected — auto-dismiss so the group exits
                    // the open list without the human having to dismiss it.
                    match work_db.dismiss_attention(&group.id, None) {
                        Ok(dismissed_group) => {
                            let dismissed_members = work_db
                                .list_attentions_for_group(&dismissed_group.id)
                                .unwrap_or_default();
                            server_state
                                .publisher
                                .publish_frontend_event_on_product(
                                    &dismissed_group.product_id,
                                    FrontendEvent::AttentionGroupUpdated {
                                        group: dismissed_group.clone(),
                                        members: dismissed_members.clone(),
                                    },
                                )
                                .await;
                            send_response(
                                &sink,
                                &request_id,
                                FrontendEvent::AttentionGroupUpdated {
                                    group: dismissed_group,
                                    members: dismissed_members,
                                },
                            );
                            return;
                        }
                        Err(err) => {
                            tracing::warn!(
                                group_id = %group.id,
                                "auto-dismiss of fully-rejected followup group failed: {err}"
                            );
                        }
                    }
                }
            }

            server_state
                .publisher
                .publish_frontend_event_on_product(
                    &group.product_id,
                    FrontendEvent::AttentionGroupUpdated {
                        group: group.clone(),
                        members: members.clone(),
                    },
                )
                .await;
            send_response(
                &sink,
                &request_id,
                FrontendEvent::AttentionGroupUpdated { group, members },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_dismiss_attention(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::DismissAttention { id, reason } = req else {
        unreachable!()
    };
    {
        match work_db.dismiss_attention(&id, reason) {
            Ok(group) => {
                let members = work_db.list_attentions_for_group(&group.id).unwrap_or_default();
                server_state
                    .publisher
                    .publish_frontend_event_on_product(
                        &group.product_id,
                        FrontendEvent::AttentionGroupUpdated {
                            group: group.clone(),
                            members: members.clone(),
                        },
                    )
                    .await;
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::AttentionGroupUpdated { group, members },
                );
            }
            Err(err) => {
                send_work_error(&sink, &request_id, &err);
            }
        }
    }
}

pub(super) async fn handle_action_attention_group(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::ActionAttentionGroup {
        id,
        skip_unanswered,
        member_overrides,
    } = req
    else {
        unreachable!()
    };
    let actor = if server_state.classify_peer(peer_pid).is_worker() {
        boss_protocol::LAST_STATUS_ACTOR_ENGINE
    } else {
        super::process_signals::resolve_status_actor(&server_state, peer_pid)
    };
    let provenance = super::process_signals::resolve_write_basis(
        &server_state,
        peer_pid,
        &session_id,
        &request_id,
        "rpc:action_attention_group",
    )
    .await;
    match work_db.action_attention_group_as_actor_with_provenance(
        &id,
        skip_unanswered,
        &member_overrides,
        &GhPrStateChecker,
        actor,
        Some(&provenance),
    ) {
        Ok(ActionedAttentionGroup {
            group,
            produced_work_item_ids,
        }) => {
            let mut release_ids = Vec::new();
            for item_id in &produced_work_item_ids {
                if let Ok(item) = work_db.get_work_item(item_id) {
                    for exec_id in super::handler_helpers::terminal_chore_executions_to_release(&work_db, &item) {
                        if !release_ids.contains(&exec_id) {
                            release_ids.push(exec_id);
                        }
                    }
                }
            }
            if !release_ids.is_empty() {
                let handler = server_state.completion_handler.clone();
                boss_task_scope::spawn(async move {
                    for execution_id in release_ids {
                        handler.force_release(&execution_id).await;
                    }
                });
            }
            let members = work_db.list_attentions_for_group(&group.id).unwrap_or_default();
            // Live-update the Notifications window + inline doc surface.
            server_state
                .publisher
                .publish_frontend_event_on_product(
                    &group.product_id,
                    FrontendEvent::AttentionGroupActioned {
                        group: group.clone(),
                        members: members.clone(),
                    },
                )
                .await;
            // Refresh the kanban / work tree so the produced revision
            // or tasks appear without a manual reload.
            if !produced_work_item_ids.is_empty() {
                publish_work_invalidation(
                    &server_state,
                    &session_id,
                    &request_id,
                    vec![work_product_topic(&group.product_id)],
                    "attention_group_actioned",
                    Some(group.product_id.clone()),
                    produced_work_item_ids,
                )
                .await;
            }
            send_response(
                &sink,
                &request_id,
                FrontendEvent::AttentionGroupActioned { group, members },
            );
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

impl ServerState {
    /// Recover submissions after restart and retry transient PR-probe failures.
    /// The action transaction preserves answers and creates each artifact once.
    pub(super) fn start_attention_submission_monitor(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        boss_task_scope::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                let Some(state) = weak.upgrade() else { return };
                let db = state.work_db.clone();
                let checker = state.pr_state_checker.clone();
                let results =
                    tokio::task::spawn_blocking(move || db.submit_resolved_question_groups(checker.as_ref())).await;
                match results {
                    Ok(Ok(groups)) => {
                        for result in groups {
                            match result {
                                Ok(actioned) => {
                                    let members = state
                                        .work_db
                                        .list_attentions_for_group(&actioned.group.id)
                                        .unwrap_or_default();
                                    state
                                        .publisher
                                        .publish_frontend_event_on_product(
                                            &actioned.group.product_id,
                                            FrontendEvent::AttentionGroupActioned {
                                                group: actioned.group.clone(),
                                                members,
                                            },
                                        )
                                        .await;
                                    if !actioned.produced_work_item_ids.is_empty() {
                                        publish_work_invalidation(
                                            &state,
                                            "attention_submission",
                                            "attention_submission",
                                            vec![work_product_topic(&actioned.group.product_id)],
                                            "attention_group_actioned",
                                            Some(actioned.group.product_id.clone()),
                                            actioned.produced_work_item_ids,
                                        )
                                        .await;
                                    }
                                }
                                Err(error) => tracing::warn!(%error, "resolved question submission will retry"),
                            }
                        }
                    }
                    other => tracing::warn!(?other, "could not recover resolved question submissions"),
                }
            }
        });
    }
}

#[cfg(test)]
mod submission_tests {
    use super::*;

    #[tokio::test]
    async fn pending_question_answers_close_without_another_request() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(boss_protocol::CreateProductInput::builder().name("Questions").build())
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Design")
                    .no_design_task(true)
                    .autostart(false)
                    .build(),
            )
            .unwrap();
        let (member, group) = state
            .work_db
            .create_attention(
                boss_protocol::CreateAttentionInput::builder()
                    .kind("question")
                    .group_key("automatic-submission-test")
                    .association_project_id(&project.id)
                    .source_kind("manual")
                    .question_type("prompt")
                    .prompt_text("Which layout?")
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .answer_attention(&member.id, Some("Two columns".into()), false, false)
            .unwrap();
        state.start_attention_submission_monitor();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if state.work_db.get_attention_group(&group.id).unwrap().state == "actioned" {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("automatic submission must consume pending answers");
        let closed = state.work_db.get_attention_group(&group.id).unwrap();
        assert!(closed.produced_artifact_ref.is_some());
        let members = state.work_db.list_attentions_for_group(&group.id).unwrap();
        assert_eq!(members[0].answer.as_deref(), Some("Two columns"));
    }
}
