//! Consolidated `FrontendRequest::CoordinatorThreads` handler backing
//! `boss coordinator thread` (`list`, `show`, `tag`, `untag`, `rename`,
//! `close`, `reopen`).
//!
//! Enforces:
//! - Interactive `PeerClass::Coordinator` and human terminal (`PeerClass::Other`)
//!   callers only; `Worker`, `Progression`, and `BackgroundCoordinator` are
//!   refused with `FrontendEvent::WorkerTierDenied`.
//! - Kill-switch feature flag `coordinator_threads` (disables mutations and
//!   returns empty `list` with `threads_enabled: false` while leaving durable
//!   `show` reads inspectable).
//! - Fail-closed redaction via `server_state.conversation_redactor()` and
//!   `CredentialRedactor` on every cross-session `show` excerpt read from
//!   perpetual `WorkDb` history.

use std::collections::HashMap;

use boss_engine_coordinator_chat::CredentialRedactor;
use boss_engine_utils::string_clip::floor_char_boundary;
use boss_protocol::{
    CoordinatorChatItemKind, CoordinatorChatItemThreadTags, CoordinatorChatMessageRole,
    CoordinatorThreadCreationTrigger, CoordinatorThreadExcerpt, CoordinatorThreadLink, CoordinatorThreadLinkKind,
    CoordinatorThreadStatus, CoordinatorThreadSummary, CoordinatorThreadsOperation, CoordinatorThreadsOutcome,
    WorkItem, WorkItemSelector, parse_work_item_selector,
};

use super::*;

const DEFAULT_SHOW_LIMIT: u32 = 50;
const MAX_SHOW_LIMIT: u32 = 500;
const MAX_EXCERPT_BYTES: usize = 2048;

pub(super) async fn handle_coordinator_threads(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        server_state,
        work_db,
        sink,
        request_id,
        peer_pid,
        ..
    } = ctx;
    let FrontendRequest::CoordinatorThreads { operation } = req else {
        unreachable!()
    };

    // Defense-in-depth peer confinement alongside `worker_tier_denial` and
    // `background_confinement::coordinator_denial`.
    let peer = server_state.classify_peer(peer_pid);
    let unverified_bg =
        matches!(peer, PeerClass::Other) && peer_pid.is_none() && server_state.current_bg_coordinator_pid().is_some();
    if unverified_bg || matches!(peer, PeerClass::BackgroundCoordinator) {
        send_response(
            &sink,
            &request_id,
            FrontendEvent::WorkerTierDenied {
                denial: WorkerTierDenial {
                    verb: "CoordinatorThreads".to_owned(),
                    reason: WorkerTierDenialReason::HumanOnly,
                    message: "This action requires the human or interactive coordinator; the background coordinator cannot access coordinator threads.".to_owned(),
                    use_instead: None,
                },
            },
        );
        return;
    }
    if peer.is_agent() {
        let denial = if peer.is_progression() {
            WorkerTierDenial::progression(
                "CoordinatorThreads",
                WorkerTierDenialReason::ProgressionScope,
                "progression sessions are limited to reads and enabled proposal kinds.",
                None,
            )
        } else {
            WorkerTierDenial::closed("CoordinatorThreads", WorkerTierDenialReason::CoordinatorOnly)
        };
        send_response(&sink, &request_id, FrontendEvent::WorkerTierDenied { denial });
        return;
    }

    let threads_enabled = coordinator_threads::enabled(&server_state);
    if !threads_enabled {
        match &operation {
            CoordinatorThreadsOperation::List { .. } => {
                send_response(
                    &sink,
                    &request_id,
                    FrontendEvent::CoordinatorThreadsResult {
                        outcome: CoordinatorThreadsOutcome::List {
                            threads: Vec::new(),
                            threads_enabled: false,
                        },
                    },
                );
                return;
            }
            CoordinatorThreadsOperation::Show { .. } => {
                // Durable history reads remain available when the switch is off;
                // proceed below and report `threads_enabled: false`.
            }
            CoordinatorThreadsOperation::Tag { .. }
            | CoordinatorThreadsOperation::Untag { .. }
            | CoordinatorThreadsOperation::Rename { .. }
            | CoordinatorThreadsOperation::Close { .. }
            | CoordinatorThreadsOperation::Reopen { .. } => {
                send_work_error(&sink, &request_id, "coordinator threads are disabled");
                return;
            }
        }
    }

    let selected_product = server_state
        .selected_product_state()
        .await
        .product_id()
        .map(str::to_owned);
    let live_turn_uid = match &operation {
        CoordinatorThreadsOperation::Tag { turn: Some(t), .. }
        | CoordinatorThreadsOperation::Untag { turn: Some(t), .. }
            if t.trim().eq_ignore_ascii_case("current") =>
        {
            resolve_live_turn_uid(&server_state).await
        }
        _ => None,
    };

    let redactor = server_state.conversation_redactor();
    let db = work_db.clone();
    let is_mutation = !matches!(
        operation,
        CoordinatorThreadsOperation::List { .. } | CoordinatorThreadsOperation::Show { .. }
    );
    let result = tokio::task::spawn_blocking(move || {
        execute_operation(
            &db,
            redactor.as_ref(),
            operation,
            selected_product.as_deref(),
            live_turn_uid.as_deref(),
            threads_enabled,
        )
    })
    .await;

    match result {
        Ok(Ok((outcome, publish_payload))) => {
            if is_mutation && let Some((threads, item_threads)) = publish_payload {
                coordinator_threads::publish(&server_state, threads, item_threads).await;
            }
            send_response(&sink, &request_id, FrontendEvent::CoordinatorThreadsResult { outcome });
        }
        Ok(Err(err)) => send_work_error(&sink, &request_id, format!("{err:#}")),
        Err(err) => send_work_error(&sink, &request_id, format!("coordinator threads task failed: {err}")),
    }
}

type PublishPayload = Option<(Vec<CoordinatorThreadSummary>, Vec<CoordinatorChatItemThreadTags>)>;

async fn resolve_live_turn_uid(server_state: &ServerState) -> Option<String> {
    let service = server_state.live_coordinator_chat_service()?;
    let generation_id = service.generation_id().to_owned();
    let snapshot = service.attribution_snapshot().await.ok()?;
    let turn = snapshot.turns.last()?;
    Some(format!("gen:{generation_id}:{}", turn.turn_id))
}

fn execute_operation(
    db: &WorkDb,
    redactor: &dyn boss_engine_coordinator_chat::ConversationRedactor,
    operation: CoordinatorThreadsOperation,
    selected_product: Option<&str>,
    live_turn_uid: Option<&str>,
    threads_enabled: bool,
) -> Result<(CoordinatorThreadsOutcome, PublishPayload)> {
    let now_ms = coordinator_threads::now_ms();
    match operation {
        CoordinatorThreadsOperation::List {
            product_id,
            all_products,
            include_closed,
            search,
        } => {
            let search = search.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let mut threads = if all_products {
                let mut open = db.list_all_coordinator_threads(false, search, 500)?;
                if include_closed {
                    open.extend(db.list_all_coordinator_threads(true, search, 500)?);
                    open.sort_by(|a, b| (&b.last_activity_at, &b.id).cmp(&(&a.last_activity_at, &a.id)));
                }
                open
            } else {
                let resolved_product = match product_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(selector) => Some(resolve_product_selector(db, selector)?),
                    None => selected_product.map(str::to_owned),
                };
                match resolved_product {
                    Some(pid) => {
                        let mut open = db.list_coordinator_threads(&pid, false, search, 500)?;
                        if include_closed {
                            open.extend(db.list_coordinator_threads(&pid, true, search, 500)?);
                            open.sort_by(|a, b| (&b.last_activity_at, &b.id).cmp(&(&a.last_activity_at, &a.id)));
                        }
                        open
                    }
                    None => Vec::new(),
                }
            };
            threads.dedup_by(|a, b| a.id == b.id);
            Ok((
                CoordinatorThreadsOutcome::List {
                    threads,
                    threads_enabled,
                },
                None,
            ))
        }
        CoordinatorThreadsOperation::Show { selector, limit } => {
            let effective_limit = limit.unwrap_or(DEFAULT_SHOW_LIMIT).clamp(1, MAX_SHOW_LIMIT);
            // Fail closed if the session handoff credential cannot be loaded for exact redaction.
            let known_secrets = match db.coordinator_handoff_authorization() {
                Ok(Some(secret)) => CredentialRedactor::new(secret),
                Ok(None) => CredentialRedactor::none(),
                Err(err) => anyhow::bail!("fail-closed redaction error: could not read session authorization: {err}"),
            };
            let thread = db.resolve_coordinator_thread(&selector)?;
            let total_items = db.count_coordinator_thread_items(&thread.id)?;
            let page = db.fetch_coordinator_thread_history_page(None, None, Some(&thread.id), effective_limit)?;
            let driver_by_session: HashMap<&str, &str> = page
                .session_dividers
                .iter()
                .map(|divider| (divider.session_id.as_str(), divider.driver.as_str()))
                .collect();
            let mut excerpts = Vec::new();
            for historical in &page.items {
                let Some((kind, role, raw_text)) = extract_excerpt_fields(&historical.item.kind) else {
                    continue;
                };
                let redacted = redactor
                    .redact_message(&raw_text, &known_secrets)
                    .map_err(|err| anyhow::anyhow!("fail-closed redaction error: {err}"))?;
                let Some(text) = redacted else {
                    continue;
                };
                let text = clip_excerpt(&text, MAX_EXCERPT_BYTES);
                let driver = driver_by_session
                    .get(historical.session_id.as_str())
                    .copied()
                    .unwrap_or("unknown");
                excerpts.push(
                    CoordinatorThreadExcerpt::builder()
                        .item_uid(&historical.item_uid)
                        .session_id(&historical.session_id)
                        .turn_uid(&historical.turn_uid)
                        .created_at_ms(historical.created_at_ms)
                        .driver(driver)
                        .kind(kind)
                        .text(text)
                        .maybe_role(role)
                        .build(),
                );
            }
            let truncated = page.next_cursor.is_some() || total_items > page.items.len();
            Ok((
                CoordinatorThreadsOutcome::Show {
                    thread: Box::new(thread),
                    excerpts,
                    total_items,
                    truncated,
                    threads_enabled,
                },
                None,
            ))
        }
        CoordinatorThreadsOperation::Tag {
            thread_id,
            new_title,
            product_id,
            turn,
            link,
        } => {
            let thread_id = thread_id.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let new_title = new_title.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let turn = turn.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let link = link.as_deref().map(str::trim).filter(|s| !s.is_empty());

            match (thread_id, new_title) {
                (Some(_), Some(_)) => anyhow::bail!("specify either --thread or --new, not both"),
                (None, None) => anyhow::bail!("specify --thread <id> or --new \"<title>\""),
                (Some(_), None) if turn.is_none() && link.is_none() => {
                    anyhow::bail!("specify at least one of --turn or --link when tagging an existing thread")
                }
                _ => {}
            }

            let explicit_product = match product_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(selector) => Some(resolve_product_selector(db, selector)?),
                None => None,
            };

            let mut thread = if let Some(tid) = thread_id {
                db.resolve_coordinator_thread(tid)?
            } else {
                let title = new_title.expect("validated above");
                let resolved_link_product = if let Some(raw_link) = link {
                    let (_, link_product) =
                        resolve_link_target(db, raw_link, explicit_product.as_deref().or(selected_product))?;
                    Some(link_product)
                } else {
                    None
                };
                let primary_product_id = explicit_product
                    .clone()
                    .or(resolved_link_product)
                    .or_else(|| selected_product.map(str::to_owned))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "product is required to create a new thread; pass --product <selector> or --link <id>"
                        )
                    })?;
                let id = format!("thr_manual_{}", &boss_engine_utils::token::generate_token()[..16]);
                let summary = CoordinatorThreadSummary::builder()
                    .id(id)
                    .primary_product_id(&primary_product_id)
                    .product_source("explicit")
                    .title(title)
                    .title_source("manual")
                    .status(CoordinatorThreadStatus::Active)
                    .creation_trigger(CoordinatorThreadCreationTrigger::Manual)
                    .created_at(now_ms)
                    .updated_at(now_ms)
                    .last_activity_at(now_ms)
                    .product_ids(vec![primary_product_id])
                    .build();
                db.save_coordinator_thread(&summary)?
            };

            if let Some(raw_link) = link {
                let (resolved_link, _) = resolve_link_target(
                    db,
                    raw_link,
                    explicit_product.as_deref().or(Some(thread.primary_product_id.as_str())),
                )?;
                thread = db.link_coordinator_thread_target(&thread.id, &resolved_link, now_ms)?;
            }

            let mut tagged_items = 0usize;
            let mut item_threads = Vec::new();
            if let Some(raw_turn) = turn {
                let turn_uid = resolve_turn_uid(db, raw_turn, live_turn_uid)?;
                tagged_items = db.tag_coordinator_thread_turn(&thread.id, &turn_uid, "cli_manual", now_ms)?;
                let item_uids = db.coordinator_history_turn_item_uids(&turn_uid)?;
                item_threads = db.coordinator_chat_item_thread_tags(&item_uids)?;
                thread = db
                    .get_coordinator_thread(&thread.id)?
                    .context("tagged thread missing")?;
            }

            Ok((
                CoordinatorThreadsOutcome::Updated {
                    thread: Box::new(thread.clone()),
                    tagged_items,
                    untagged_items: 0,
                    threads_enabled,
                },
                Some((vec![thread], item_threads)),
            ))
        }
        CoordinatorThreadsOperation::Untag { thread_id, turn, link } => {
            let turn = turn.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let link = link.as_deref().map(str::trim).filter(|s| !s.is_empty());
            anyhow::ensure!(
                turn.is_some() || link.is_some(),
                "specify at least one of --turn or --link when untagging a thread"
            );
            let mut thread = db.resolve_coordinator_thread(&thread_id)?;

            if let Some(raw_link) = link {
                let (resolved_link, _) = resolve_link_target(db, raw_link, Some(thread.primary_product_id.as_str()))?;
                thread = db.unlink_coordinator_thread_target(&thread.id, &resolved_link, now_ms)?;
            }

            let mut untagged_items = 0usize;
            let mut item_threads = Vec::new();
            if let Some(raw_turn) = turn {
                let turn_uid = resolve_turn_uid(db, raw_turn, live_turn_uid)?;
                let item_uids = db.coordinator_history_turn_item_uids(&turn_uid)?;
                untagged_items = db.untag_coordinator_thread_turn(&thread.id, &turn_uid)?;
                let remaining = db.coordinator_chat_item_thread_tags(&item_uids)?;
                let mut by_uid: HashMap<String, Vec<String>> = remaining
                    .into_iter()
                    .map(|tag| (tag.item_uid, tag.thread_ids))
                    .collect();
                for uid in item_uids {
                    let thread_ids = by_uid.remove(&uid).unwrap_or_default();
                    item_threads.push(CoordinatorChatItemThreadTags {
                        item_uid: uid,
                        thread_ids,
                    });
                }
                thread = db
                    .get_coordinator_thread(&thread.id)?
                    .context("untagged thread missing")?;
            }

            Ok((
                CoordinatorThreadsOutcome::Updated {
                    thread: Box::new(thread.clone()),
                    tagged_items: 0,
                    untagged_items,
                    threads_enabled,
                },
                Some((vec![thread], item_threads)),
            ))
        }
        CoordinatorThreadsOperation::Rename {
            thread_id,
            title,
            status_line,
        } => {
            let existing = db.resolve_coordinator_thread(&thread_id)?;
            let updated = db.rename_coordinator_thread(&existing.id, &title, status_line.as_deref(), now_ms)?;
            Ok((
                CoordinatorThreadsOutcome::Updated {
                    thread: Box::new(updated.clone()),
                    tagged_items: 0,
                    untagged_items: 0,
                    threads_enabled,
                },
                Some((vec![updated], Vec::new())),
            ))
        }
        CoordinatorThreadsOperation::Close { thread_id } => {
            let existing = db.resolve_coordinator_thread(&thread_id)?;
            let updated = db.set_coordinator_thread_closed(&existing.id, true, now_ms)?;
            Ok((
                CoordinatorThreadsOutcome::Updated {
                    thread: Box::new(updated.clone()),
                    tagged_items: 0,
                    untagged_items: 0,
                    threads_enabled,
                },
                Some((vec![updated], Vec::new())),
            ))
        }
        CoordinatorThreadsOperation::Reopen { thread_id } => {
            let existing = db.resolve_coordinator_thread(&thread_id)?;
            let updated = db.set_coordinator_thread_closed(&existing.id, false, now_ms)?;
            Ok((
                CoordinatorThreadsOutcome::Updated {
                    thread: Box::new(updated.clone()),
                    tagged_items: 0,
                    untagged_items: 0,
                    threads_enabled,
                },
                Some((vec![updated], Vec::new())),
            ))
        }
    }
}

fn resolve_product_selector(db: &WorkDb, selector: &str) -> Result<String> {
    let products = db.list_products()?;
    let matches: Vec<_> = products
        .into_iter()
        .filter(|p| p.id == selector || p.slug.eq_ignore_ascii_case(selector) || p.name.eq_ignore_ascii_case(selector))
        .collect();
    match matches.len() {
        0 => anyhow::bail!("unknown product: {selector}"),
        1 => Ok(matches[0].id.clone()),
        _ => anyhow::bail!("ambiguous product selector: {selector}"),
    }
}

fn resolve_turn_uid(db: &WorkDb, raw: &str, live_turn_uid: Option<&str>) -> Result<String> {
    if raw.eq_ignore_ascii_case("current") {
        if let Some(candidate) = live_turn_uid
            && db.coordinator_history_turn_exists(candidate)?
        {
            return Ok(candidate.to_owned());
        }
        return db
            .latest_coordinator_history_turn_uid()?
            .ok_or_else(|| anyhow::anyhow!("no coordinator history turn is recorded yet"));
    }
    anyhow::ensure!(db.coordinator_history_turn_exists(raw)?, "unknown history turn: {raw}");
    Ok(raw.to_owned())
}

fn resolve_link_target(
    db: &WorkDb,
    raw: &str,
    default_product_id: Option<&str>,
) -> Result<(CoordinatorThreadLink, String)> {
    let scoped = match (parse_work_item_selector(raw), default_product_id) {
        (WorkItemSelector::ShortId(n), Some(product_id)) => format!("{product_id}/{n}"),
        _ => raw.to_owned(),
    };
    let canonical = db
        .resolve_work_item_ref_strict(&scoped)
        .or_else(|_| db.resolve_work_item_ref_strict(raw))?;
    let item = db.get_work_item(&canonical)?;
    match item {
        WorkItem::Project(project) => Ok((
            CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::Project,
                target_id: project.id,
                product_id: Some(project.product_id.clone()),
            },
            project.product_id,
        )),
        WorkItem::Task(task) | WorkItem::Chore(task) => Ok((
            CoordinatorThreadLink {
                target_kind: CoordinatorThreadLinkKind::WorkItem,
                target_id: task.id,
                product_id: Some(task.product_id.clone()),
            },
            task.product_id,
        )),
        WorkItem::Product(product) => anyhow::bail!(
            "cannot link product {} ({}) directly; pass a project or task/chore id",
            product.slug,
            product.id
        ),
    }
}

fn extract_excerpt_fields(kind: &CoordinatorChatItemKind) -> Option<(&'static str, Option<&'static str>, String)> {
    match kind {
        CoordinatorChatItemKind::Message(message) => {
            if message.hidden_from_chat {
                return None;
            }
            let role = match message.role {
                CoordinatorChatMessageRole::Operator => "operator",
                CoordinatorChatMessageRole::Coordinator => "coordinator",
                CoordinatorChatMessageRole::Engine => "engine",
                CoordinatorChatMessageRole::Peer => "peer",
                CoordinatorChatMessageRole::Unknown => "unknown",
            };
            let text = message.text.trim();
            if text.is_empty() {
                return None;
            }
            Some(("message", Some(role), text.to_owned()))
        }
        CoordinatorChatItemKind::Notice(notice) => {
            let text = notice.text.trim();
            if text.is_empty() {
                return None;
            }
            Some(("notice", None, text.to_owned()))
        }
        CoordinatorChatItemKind::Agent(agent) => {
            let status = match agent.status {
                boss_protocol::CoordinatorChatAgentStatus::Running => "running",
                boss_protocol::CoordinatorChatAgentStatus::Completed => "completed",
                boss_protocol::CoordinatorChatAgentStatus::Failed => "failed",
                boss_protocol::CoordinatorChatAgentStatus::Stopped => "stopped",
                boss_protocol::CoordinatorChatAgentStatus::Unknown => "unknown",
            };
            let text = match agent
                .latest_activity
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(activity) => format!("{} ({status}): {activity}", agent.name),
                None => format!("{} ({status})", agent.name),
            };
            Some(("agent", None, text))
        }
        CoordinatorChatItemKind::ToolCall(tool) => {
            let title = tool.title.trim();
            if title.is_empty() {
                return None;
            }
            Some(("tool_call", None, title.to_owned()))
        }
        CoordinatorChatItemKind::Thought(_)
        | CoordinatorChatItemKind::PermissionRequest(_)
        | CoordinatorChatItemKind::TurnBoundary(_)
        | CoordinatorChatItemKind::Usage(_)
        | CoordinatorChatItemKind::Unknown => None,
    }
}

fn clip_excerpt(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = "…";
    let cut = floor_char_boundary(text, max_bytes.saturating_sub(suffix.len()));
    format!("{}{suffix}", text[..cut].trim_end())
}
