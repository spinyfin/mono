//! `FrontendRequest` handlers — attention items and groups.
//!
//! Split out of `app.rs`; each handler is dispatched from the
//! `handle_frontend_connection` match. Pure structural move — no
//! behavioural change. See [`super::Dispatch`] for the per-request
//! context every handler receives.

use super::*;
use boss_work_db::WriteAttribution;

use boss_protocol::WorkAttentionItem;

pub(super) async fn handle_create_attention_item(ctx: Dispatch, req: rpc::CreateAttentionItem) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::CreateAttentionItem { input } = req;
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

pub(super) async fn handle_list_attention_items(ctx: Dispatch, req: rpc::ListAttentionItems) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListAttentionItems { execution_id } = req;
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

pub(super) async fn handle_get_attention_item(ctx: Dispatch, req: rpc::GetAttentionItem) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetAttentionItem { id } = req;
    match work_db.get_attention_item(&id) {
        Ok(item) => {
            send_response(&sink, &request_id, FrontendEvent::AttentionItemResult { item });
        }
        Err(err) => {
            send_work_error(&sink, &request_id, &err);
        }
    }
}

pub(super) async fn handle_list_attention_items_for_work_item(ctx: Dispatch, req: rpc::ListAttentionItemsForWorkItem) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListAttentionItemsForWorkItem { work_item_id } = req;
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
pub(super) async fn handle_accept_deferred_scope_attention(ctx: Dispatch, req: rpc::AcceptDeferredScopeAttention) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::AcceptDeferredScopeAttention { id } = req;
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
pub(super) async fn handle_create_task_from_deferred_scope_attention(
    ctx: Dispatch,
    req: rpc::CreateTaskFromDeferredScopeAttention,
) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        ..
    } = ctx;
    let rpc::CreateTaskFromDeferredScopeAttention { attention_id } = req;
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
pub(super) async fn handle_list_deferred_scope_attentions(ctx: Dispatch, req: rpc::ListDeferredScopeAttentions) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListDeferredScopeAttentions { product_id } = req;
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
pub(super) async fn handle_list_attention_merges(ctx: Dispatch, req: rpc::ListAttentionMerges) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListAttentionMerges { attention_id } = req;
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

pub(super) async fn handle_list_attention_groups(ctx: Dispatch, req: rpc::ListAttentionGroups) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::ListAttentionGroups {
        product_id,
        project_id,
        task_id,
        kind,
        state,
    } = req;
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

pub(super) async fn handle_get_attention_group(ctx: Dispatch, req: rpc::GetAttentionGroup) {
    let Dispatch {
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::GetAttentionGroup { id } = req;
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

pub(super) async fn handle_create_attention(ctx: Dispatch, req: rpc::CreateAttention) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::CreateAttention { input } = req;
    {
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

pub(super) async fn handle_answer_attention(ctx: Dispatch, req: rpc::AnswerAttention) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::AnswerAttention {
        id,
        answer,
        skip,
        dismiss,
    } = req;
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
        "rpc:answer_attention",
    )
    .await;
    match work_db.answer_attention_with_attribution(
        &id,
        answer,
        skip,
        dismiss,
        WriteAttribution {
            actor,
            provenance: None,
        },
    ) {
        Ok(group) => {
            let members = work_db.list_attentions_for_group(&group.id).unwrap_or_default();

            // When the last open member is resolved,
            // auto-action (if any accepted) or auto-dismiss (all rejected)
            // so the group closes without a separate human gesture.
            if !members.is_empty() && members.iter().all(|m| m.answer_state != "open") {
                if members.iter().any(|m| m.answer_state == "answered") {
                    match server_state
                        .submit_attention_group(
                            &group.id,
                            false,
                            &Default::default(),
                            actor,
                            &provenance,
                            (&session_id, &request_id),
                        )
                        .await
                    {
                        Ok(event) => {
                            send_response(&sink, &request_id, event);
                            return;
                        }
                        Err(err) => {
                            if err
                                .downcast_ref::<boss_work_db::DesignQuestionCollectionInProgressError>()
                                .is_none()
                            {
                                tracing::warn!(
                                    group_id = %group.id,
                                    "auto-action of fully-resolved attention group failed: {err}"
                                );
                            }
                        }
                    }
                } else if group.kind == "followup" {
                    // All followups rejected — auto-dismiss so the group exits
                    // the open list without the human having to dismiss it.
                    match work_db.dismiss_attention_with_attribution(
                        &group.id,
                        None,
                        WriteAttribution {
                            actor,
                            provenance: None,
                        },
                    ) {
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

pub(super) async fn handle_dismiss_attention(ctx: Dispatch, req: rpc::DismissAttention) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let rpc::DismissAttention { id, reason } = req;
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

pub(super) async fn handle_action_attention_group(ctx: Dispatch, req: rpc::ActionAttentionGroup) {
    let Dispatch {
        server_state,
        sink,
        session_id,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let rpc::ActionAttentionGroup {
        id,
        skip_unanswered,
        member_overrides,
    } = req;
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
    match server_state
        .submit_attention_group(
            &id,
            skip_unanswered,
            &member_overrides,
            actor,
            &provenance,
            (&session_id, &request_id),
        )
        .await
    {
        Ok(event) => send_response(&sink, &request_id, event),
        Err(err) => send_work_error(&sink, &request_id, &err),
    }
}

#[derive(Default)]
struct SubmissionRetry {
    next: Option<tokio::time::Instant>,
    delay: Duration,
}

impl SubmissionRetry {
    fn ready(&self, now: tokio::time::Instant) -> bool {
        self.next.is_none_or(|next| now >= next)
    }

    fn failed(&mut self, now: tokio::time::Instant) {
        self.delay = (self.delay * 2)
            .max(Duration::from_secs(10))
            .min(Duration::from_secs(300));
        self.next = Some(now + self.delay);
    }
}

impl ServerState {
    async fn submit_attention_group(
        &self,
        id: &str,
        skip_unanswered: bool,
        overrides: &std::collections::HashMap<String, boss_protocol::FollowupMemberOverride>,
        actor: &str,
        provenance: &str,
        origin: (&str, &str),
    ) -> anyhow::Result<FrontendEvent> {
        let db = self.work_db.clone();
        let checker = self.pr_state_checker.clone();
        let id = id.to_owned();
        let actor = actor.to_owned();
        let provenance = provenance.to_owned();
        let overrides = overrides.clone();
        let ActionedAttentionGroup {
            group,
            produced_work_item_ids,
        } = tokio::task::spawn_blocking(move || {
            db.action_attention_group_with_attribution(
                &id,
                skip_unanswered,
                &overrides,
                checker.as_ref(),
                WriteAttribution {
                    actor: &actor,
                    provenance: Some(&provenance),
                },
            )
        })
        .await??;
        let mut release_ids = Vec::new();
        for item_id in &produced_work_item_ids {
            if let Ok(item) = self.work_db.get_work_item(item_id) {
                let mut executions = super::handler_helpers::terminal_chore_executions_to_release(&self.work_db, &item);
                if let WorkItem::Task(task) | WorkItem::Chore(task) = &item
                    && task.is_parked()
                {
                    executions.extend(
                        self.work_db
                            .list_executions(Some(item_id))?
                            .into_iter()
                            .map(|execution| execution.id),
                    );
                }
                for exec_id in executions {
                    if !release_ids.contains(&exec_id) {
                        release_ids.push(exec_id);
                    }
                }
            }
        }
        if !release_ids.is_empty() {
            let handler = self.completion_handler.clone();
            boss_task_scope::spawn(async move {
                for execution_id in release_ids {
                    handler.force_release(&execution_id).await;
                }
            });
        }
        let members = self.work_db.list_attentions_for_group(&group.id).unwrap_or_default();
        // Live-update the Notifications window + inline doc surface.
        self.publisher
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
        tracing::info!(
            group_id = %group.id, product_id = %group.product_id,
            artifact_kind = ?group.produced_artifact_kind,
            work_item_ids = ?produced_work_item_ids,
            "attention group submission committed"
        );
        if !produced_work_item_ids.is_empty() {
            publish_work_invalidation(
                self,
                origin.0,
                origin.1,
                vec![work_product_topic(&group.product_id)],
                "attention_group_actioned",
                Some(group.product_id.clone()),
                produced_work_item_ids,
            )
            .await;
        }

        Ok(FrontendEvent::AttentionGroupActioned { group, members })
    }

    async fn recover_attention_submissions(
        &self,
        retries: &mut std::collections::HashMap<String, SubmissionRetry>,
        startup: &mut bool,
    ) {
        let ids = match self.work_db.resolved_question_group_ids() {
            Ok(ids) => ids,
            Err(error) => {
                tracing::warn!(%error, "could not list resolved question submissions");
                return;
            }
        };
        if *startup {
            tracing::info!(count = ids.len(), "recovering answered question groups at startup");
            *startup = false;
        }
        retries.retain(|id, _| ids.contains(id));
        for id in ids {
            let retry = retries.entry(id.clone()).or_default();
            if !retry.ready(tokio::time::Instant::now()) {
                continue;
            }
            let actor = match self.work_db.attention_submission_actor(&id) {
                Ok(actor) => actor,
                Err(error) => {
                    retry.failed(tokio::time::Instant::now());
                    tracing::warn!(group_id = %id, %error, "could not read answer attribution");
                    continue;
                }
            };
            match self
                .submit_attention_group(
                    &id,
                    false,
                    &Default::default(),
                    &actor,
                    "recovery:attention_answers",
                    ("attention_submission", "attention_submission"),
                )
                .await
            {
                Ok(FrontendEvent::AttentionGroupActioned { group, .. }) => {
                    tracing::info!(
                        group_id = %id, product_id = %group.product_id,
                        artifact_kind = ?group.produced_artifact_kind,
                        artifact_ref = ?group.produced_artifact_ref,
                        "recovered answered question submission"
                    );
                    retries.remove(&id);
                }
                Ok(_) => unreachable!(),
                Err(error) => {
                    retry.failed(tokio::time::Instant::now());
                    if !error.to_string().contains("dismissed") && !error.to_string().contains("already actioned") {
                        tracing::warn!(group_id = %id, %error, retry_seconds = retry.delay.as_secs(), "resolved question submission will retry");
                    }
                }
            }
        }
    }

    /// Recover submissions after restart and retry transient PR-probe failures.
    /// The action transaction preserves answers and creates each artifact once.
    pub(super) fn start_attention_submission_monitor(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        boss_task_scope::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            let mut retries = std::collections::HashMap::<String, SubmissionRetry>::new();
            let mut startup = true;
            loop {
                interval.tick().await;
                let Some(state) = weak.upgrade() else { return };
                state.recover_attention_submissions(&mut retries, &mut startup).await;
            }
        });
    }
}

#[cfg(test)]
mod submission_tests {
    use super::*;
    use boss_work_db::WorkDbTestCreators;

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
    fn dispatch(state: &Arc<ServerState>, sink: &Arc<SessionSink>, peer: Option<libc::pid_t>) -> Dispatch {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("test")
            .request_id("answer-test")
            .maybe_peer_pid(peer)
            .recv_instant(Instant::now())
            .decode_ms(0.0)
            .build()
    }

    #[tokio::test]
    async fn owner_dispositions_from_answers_and_recovery_preserve_authority() {
        for (disposition, recovery, human) in [
            ("archive", false, true),
            ("park", false, true),
            ("archive", false, false),
            ("archive", true, true),
            ("park", true, true),
            ("archive", true, false),
        ] {
            let (state, _dir) = crate::app::tests::test_server_state_with_fakes();
            let product = state
                .work_db
                .create_product(
                    boss_protocol::CreateProductInput::builder()
                        .name("Choices")
                        .repo_remote_url("https://github.com/example/repo")
                        .build(),
                )
                .unwrap();
            let task = state
                .work_db
                .create_chore(
                    boss_protocol::CreateChoreInput::builder()
                        .product_id(&product.id)
                        .name("Investigate")
                        .build(),
                )
                .unwrap();
            let execution = state
                .work_db
                .create_execution(
                    boss_protocol::CreateExecutionInput::builder()
                        .work_item_id(&task.id)
                        .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                        .status(boss_protocol::ExecutionStatus::Ready)
                        .build(),
                )
                .unwrap();
            state
                .work_db
                .start_execution_run(
                    &execution.id,
                    "worker",
                    "repo",
                    "lease-test",
                    "workspace-test",
                    _dir.path().to_str().unwrap(),
                )
                .unwrap();
            boss_engine_runtime::test_support::preserve_test_workspace(&state.work_db, &execution.id);
            crate::app::tests::register_working_worker(&state, &execution.id, 1);
            let runner = crate::app::tests::install_live_tmux_delivery(&state, &execution.id, 1, "submission-test");
            state.set_tmux_override_for_test(
                boss_tmux::Tmux::for_legacy_label_server_with_runner("/usr/bin/tmux", runner).unwrap(),
            );
            state
                .work_db
                .connect()
                .unwrap()
                .execute("UPDATE tasks SET status = 'in_review' WHERE id = ?1", [&task.id])
                .unwrap();
            let payload = serde_json::json!({
                "outcome":"blocked", "summary":"A decision is needed",
                "question":{"text":"How should work continue?", "answer_type":{
                    "kind":"multiple_choice", "choices":["Stop", "Continue"],
                    "options":[{"label":"Stop","disposition":disposition},
                               {"label":"Continue","disposition":"resume"}]
                }, "explanation":"Choose whether this work should continue."}
            });
            state
                .work_db
                .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &task.id,
                    kind: boss_protocol::ProposalKind::RunDone,
                    payload_json: &payload.to_string(),
                    idempotency_key: "choice",
                })
                .unwrap()
                .unwrap();
            let question = state
                .work_db
                .execution_operator_question(&execution.id)
                .unwrap()
                .unwrap();
            state
                .work_db
                .record_worker_awaiting_operator_answer(&execution.id, "decision", &question)
                .unwrap();
            let group = state
                .work_db
                .list_attention_groups_with_members(&product.id, None, Some(&task.id), Some("question"), None)
                .unwrap();
            let group_id = group.0[0].id.clone();
            let member_id = group.1[0].id.clone();
            let sink = crate::app::tests::make_session_sink();
            if recovery {
                state
                    .work_db
                    .answer_attention_with_attribution(
                        &member_id,
                        Some("Stop".into()),
                        false,
                        false,
                        WriteAttribution {
                            actor: if human { "human" } else { "engine" },
                            provenance: None,
                        },
                    )
                    .unwrap();
                state.start_attention_submission_monitor();
                tokio::time::timeout(Duration::from_secs(10), async {
                    while state.work_db.get_attention_group(&group_id).unwrap().state != "actioned" {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
            } else {
                let peer = if human {
                    None
                } else {
                    let pid = std::process::id() as libc::pid_t;
                    state.worker_registry.register(pid, "answering-worker");
                    Some(pid)
                };
                handle_answer_attention(
                    dispatch(&state, &sink, peer),
                    rpc::AnswerAttention {
                        id: member_id,
                        answer: Some("Stop".into()),
                        skip: false,
                        dismiss: false,
                    },
                )
                .await;
                handle_action_attention_group(
                    dispatch(&state, &sink, peer),
                    rpc::ActionAttentionGroup {
                        id: group_id.clone(),
                        skip_unanswered: false,
                        member_overrides: Default::default(),
                    },
                )
                .await;
                sink.close();
                for _ in 0..2 {
                    let reply = sink.next().await.unwrap().payload;
                    assert!(
                        matches!(reply, FrontendEvent::AttentionGroupActioned { .. }),
                        "{reply:?}"
                    );
                }
            }
            let boss_work_db::WorkItem::Chore(updated) = state.work_db.get_work_item(&task.id).unwrap() else {
                panic!()
            };
            if human {
                tokio::time::timeout(Duration::from_secs(10), async {
                    while state.worker_registry.slot_for_run(&execution.id).is_some()
                        || state
                            .work_db
                            .get_execution(&execution.id)
                            .unwrap()
                            .cube_lease_id
                            .is_some()
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("owner disposition must release the pane slot and workspace lease");
                if disposition == "archive" {
                    assert_eq!(updated.last_status_actor, "human");
                    assert_eq!(updated.status, boss_protocol::TaskStatus::Archived);
                } else {
                    assert_eq!(updated.last_status_actor, "engine");
                    assert!(updated.is_parked());
                    assert_eq!(updated.parked_by.as_deref(), Some("human"));
                }
                assert_eq!(
                    state.work_db.list_tasks(&product.id, None, None, true).unwrap().len(),
                    1
                );
            } else {
                assert_ne!(updated.status, boss_protocol::TaskStatus::Archived);
                assert_eq!(
                    state.work_db.list_tasks(&product.id, None, None, true).unwrap().len(),
                    2
                );
            }
        }
    }

    #[tokio::test]
    async fn skipping_every_question_keeps_the_group_editable() {
        let (state, _dir) = crate::app::tests::test_server_state();
        let product = state
            .work_db
            .create_product(boss_protocol::CreateProductInput::builder().name("Skipped").build())
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Questions")
                    .no_design_task(true)
                    .build(),
            )
            .unwrap();
        let (member, group) = state
            .work_db
            .create_attention(
                boss_protocol::CreateAttentionInput::builder()
                    .kind("question")
                    .group_key("skip-questions")
                    .association_project_id(&project.id)
                    .source_kind("manual")
                    .question_type("prompt")
                    .prompt_text("Which layout?")
                    .build(),
            )
            .unwrap();
        let sink = crate::app::tests::make_session_sink();
        handle_answer_attention(
            dispatch(&state, &sink, None),
            rpc::AnswerAttention {
                id: member.id.clone(),
                answer: None,
                skip: true,
                dismiss: false,
            },
        )
        .await;
        assert_ne!(state.work_db.get_attention_group(&group.id).unwrap().state, "dismissed");
        state
            .work_db
            .answer_attention(&member.id, Some("Columns".into()), false, false)
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn submission_retry_caps_attempts_for_a_persistently_failing_checker() {
        struct Failing(std::sync::atomic::AtomicUsize);
        impl boss_work_db::PrStateChecker for Failing {
            fn check(&self, _: &str) -> anyhow::Result<boss_work_db::PrOpenState> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("offline")
            }
        }
        let checker = Arc::new(Failing(std::sync::atomic::AtomicUsize::new(0)));
        let (state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(checker.clone());
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Probe retries")
                    .repo_remote_url("https://github.com/example/repo")
                    .build(),
            )
            .unwrap();
        let task = state
            .work_db
            .create_chore(
                boss_protocol::CreateChoreInput::builder()
                    .product_id(&product.id)
                    .name("Source")
                    .build(),
            )
            .unwrap();
        state.work_db.connect().unwrap().execute(
            "UPDATE tasks SET pr_url = 'https://github.com/example/repo/pull/1', status = 'in_review' WHERE id = ?1", [&task.id],
        ).unwrap();
        let (member, group) = state
            .work_db
            .create_attention(
                boss_protocol::CreateAttentionInput::builder()
                    .kind("question")
                    .association_task_id(&task.id)
                    .source_task_id(&task.id)
                    .group_key("retry-test")
                    .source_kind("manual")
                    .question_type("prompt")
                    .prompt_text("Which layout?")
                    .build(),
            )
            .unwrap();
        state
            .work_db
            .answer_attention(&member.id, Some("Columns".into()), false, false)
            .unwrap();
        let mut retries = Default::default();
        let mut startup = true;
        for _ in 0..=120 {
            state.recover_attention_submissions(&mut retries, &mut startup).await;
            tokio::time::advance(Duration::from_secs(5)).await;
        }
        assert_eq!(checker.0.load(std::sync::atomic::Ordering::Relaxed), 6);
        assert_eq!(retries[&group.id].delay, Duration::from_secs(300));
        assert_eq!(
            state.work_db.get_attention_group(&group.id).unwrap().state,
            "partially_answered"
        );
    }

    #[tokio::test]
    async fn answering_only_design_question_before_collection_completes_waits_for_boundary() {
        let checker = Arc::new(boss_work_db::FakePrStateChecker::always(
            boss_work_db::PrOpenState::Open,
        ));
        let (state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(checker.clone());
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Design Q")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Questions")
                    .build(),
            )
            .unwrap();
        let design = state
            .work_db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|task| task.kind == boss_protocol::TaskKind::Design)
            .unwrap();
        state
            .work_db
            .update_work_item(
                &design.id,
                boss_protocol::WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some("https://github.com/spinyfin/mono/pull/6029".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let execution = state
            .work_db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&design.id)
                    .kind(boss_protocol::ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let payload = boss_protocol::DesignQuestionProposalPayload {
            question_type: "yes_no".into(),
            prompt: "Gate behind a flag?".into(),
            heading: "rollout".into(),
            recommendation: "Yes.".into(),
            choices: Vec::new(),
        };
        let submitted = state
            .work_db
            .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
                execution_id: &execution.id,
                work_item_id: &design.id,
                kind: boss_protocol::ProposalKind::DesignQuestion,
                payload_json: &serde_json::to_string(&payload).unwrap(),
                idempotency_key: "q1",
            })
            .unwrap()
            .unwrap()
            .proposal;
        let member_id = submitted.applied_ref.unwrap();

        let sink = crate::app::tests::make_session_sink();
        handle_answer_attention(
            dispatch(&state, &sink, None),
            rpc::AnswerAttention {
                id: member_id,
                answer: Some("yes".into()),
                skip: false,
                dismiss: false,
            },
        )
        .await;
        sink.close();
        let reply = sink.next().await.unwrap().payload;
        assert!(
            matches!(reply, FrontendEvent::AttentionGroupUpdated { .. }),
            "expected stored-answer update while collecting, got {reply:?}"
        );
        assert!(
            state
                .work_db
                .list_tasks(&product.id, Some(&project.id), None, false)
                .unwrap()
                .iter()
                .all(|task| task.kind != boss_protocol::TaskKind::Revision),
            "answering before collection completes must not create a revision"
        );

        assert!(
            state
                .work_db
                .complete_design_question_collection(
                    &design.id,
                    &execution.id,
                    "https://github.com/spinyfin/mono/pull/6029",
                )
                .unwrap()
        );
        let outcomes = state.work_db.submit_resolved_question_groups(checker.as_ref()).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert_eq!(
            state
                .work_db
                .list_tasks(&product.id, Some(&project.id), None, false)
                .unwrap()
                .into_iter()
                .filter(|task| task.kind == boss_protocol::TaskKind::Revision)
                .count(),
            1
        );
    }
    #[tokio::test]
    async fn design_card_answers_recover_into_exactly_one_revision() {
        let checker = Arc::new(boss_work_db::FakePrStateChecker::always(
            boss_work_db::PrOpenState::Open,
        ));
        let (state, _dir) = crate::app::tests::test_server_state_with_pr_state_checker(checker.clone());
        let product = state
            .work_db
            .create_product(
                boss_protocol::CreateProductInput::builder()
                    .name("Design Q")
                    .repo_remote_url("https://github.com/spinyfin/mono")
                    .build(),
            )
            .unwrap();
        let project = state
            .work_db
            .create_project(
                boss_protocol::CreateProjectInput::builder()
                    .product_id(&product.id)
                    .name("Questions")
                    .build(),
            )
            .unwrap();
        let design = state
            .work_db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .find(|task| task.kind == boss_protocol::TaskKind::Design)
            .unwrap();
        state
            .work_db
            .update_work_item(
                &design.id,
                boss_protocol::WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some("https://github.com/spinyfin/mono/pull/6029".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        let execution = state
            .work_db
            .create_execution(
                boss_protocol::CreateExecutionInput::builder()
                    .work_item_id(&design.id)
                    .kind(boss_protocol::ExecutionKind::ProjectDesign)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let mut retries = Default::default();
        let mut startup = true;
        for (index, prompt) in ["Use a flag?", "Keep the reader?"].iter().enumerate() {
            let payload = boss_protocol::DesignQuestionProposalPayload {
                question_type: "yes_no".into(),
                prompt: (*prompt).into(),
                heading: format!("choice-{index}"),
                recommendation: "Yes.".into(),
                choices: vec![],
            };
            state
                .work_db
                .submit_worker_proposal(boss_work_db::SubmitWorkerProposalInput {
                    execution_id: &execution.id,
                    work_item_id: &design.id,
                    kind: boss_protocol::ProposalKind::DesignQuestion,
                    payload_json: &serde_json::to_string(&payload).unwrap(),
                    idempotency_key: &format!("question-{index}"),
                })
                .unwrap()
                .unwrap();
            let question = state
                .work_db
                .list_tasks(&product.id, Some(&project.id), None, false)
                .unwrap()
                .into_iter()
                .find(|task| task.id == design.id)
                .unwrap()
                .operator_question
                .unwrap();
            state
                .work_db
                .answer_operator_question(&question.id, boss_protocol::OperatorAnswer::YesNo { value: index == 0 })
                .unwrap();
            state.recover_attention_submissions(&mut retries, &mut startup).await;
            assert!(
                state
                    .work_db
                    .list_tasks(&product.id, Some(&project.id), None, false)
                    .unwrap()
                    .iter()
                    .all(|task| task.kind != boss_protocol::TaskKind::Revision)
            );
        }
        assert!(
            state
                .work_db
                .complete_design_question_collection(
                    &design.id,
                    &execution.id,
                    "https://github.com/spinyfin/mono/pull/6029"
                )
                .unwrap()
        );
        state.recover_attention_submissions(&mut retries, &mut startup).await;
        state.recover_attention_submissions(&mut retries, &mut startup).await;
        let revisions: Vec<_> = state
            .work_db
            .list_tasks(&product.id, Some(&project.id), None, false)
            .unwrap()
            .into_iter()
            .filter(|task| task.kind == boss_protocol::TaskKind::Revision)
            .collect();
        assert_eq!(revisions.len(), 1);
        assert_eq!(revisions[0].parent_task_id.as_deref(), Some(design.id.as_str()));
        assert!(revisions[0].description.contains("Use a flag?"));
        assert!(revisions[0].description.contains("Keep the reader?"));
        assert!(revisions[0].description.contains("**Answer:** yes"));
        assert!(revisions[0].description.contains("**Answer:** no"));
        assert_eq!(
            state
                .work_db
                .list_tasks(&product.id, Some(&project.id), None, false)
                .unwrap()
                .into_iter()
                .find(|task| task.id == design.id)
                .unwrap()
                .status,
            boss_protocol::TaskStatus::InReview
        );
    }
}
