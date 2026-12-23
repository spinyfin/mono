//! Coordinator thread CLI/RPC operation executor.
//!
//! Resolves product, turn, and link selectors, projects redacted `show`
//! excerpts, and applies `tag`/`untag` writes in one WorkDb transaction.
//! Peer classification, feature-flag lookup, live-turn snapshot capture,
//! dispatch, and topic publication stay in the engine app.

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::Result;
use boss_engine_coordinator_chat::CredentialRedactor;
use boss_engine_utils::iso8601::format_epoch_iso8601;
use boss_engine_utils::notes_fence::render_coordinator_conversation_fence;
use boss_engine_utils::string_clip::floor_char_boundary;
use boss_protocol::{
    CoordinatorChatItemKind, CoordinatorChatItemThreadTags, CoordinatorChatMessageRole,
    CoordinatorThreadCreationTrigger, CoordinatorThreadExcerpt, CoordinatorThreadLink, CoordinatorThreadLinkKind,
    CoordinatorThreadStatus, CoordinatorThreadSummary, CoordinatorThreadsOperation, CoordinatorThreadsOutcome,
    WorkItem, WorkItemSelector, parse_work_item_selector,
};
use boss_work_db::WorkDb;

const DEFAULT_SHOW_LIMIT: u32 = 50;
const MAX_SHOW_LIMIT: u32 = 500;
const MAX_EXCERPT_BYTES: usize = 2048;

/// Topic payload for a successful mutation: upserted threads and item badges.
pub type PublishPayload = Option<(Vec<CoordinatorThreadSummary>, Vec<CoordinatorChatItemThreadTags>)>;

/// Live chat snapshot used to resolve `--turn current`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LiveTurn {
    /// No live attribution snapshot: the terminal backend, or a snapshot that
    /// could not be read. `--turn current` is refused.
    #[default]
    Unavailable,
    /// Latest non-`Notice` span from the live snapshot, as
    /// `gen:{generation_id}:{item_id}` uids.
    Snapshot { item_uids: Vec<String> },
}

/// Execute one coordinator-threads operation against durable storage.
pub fn execute_operation(
    db: &WorkDb,
    redactor: &dyn boss_engine_coordinator_chat::ConversationRedactor,
    operation: CoordinatorThreadsOperation,
    selected_product: Option<&str>,
    live_turn: LiveTurn,
    threads_enabled: bool,
    now_ms: i64,
) -> Result<(CoordinatorThreadsOutcome, PublishPayload)> {
    match operation {
        CoordinatorThreadsOperation::List {
            product_id,
            all_products,
            include_closed,
            search,
        } => {
            let search = search.as_deref().map(str::trim).filter(|s| !s.is_empty());
            let threads = if all_products {
                db.list_coordinator_threads(None, include_closed, search, 500)?
            } else {
                let resolved_product = match product_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(selector) => Some(resolve_product_selector(db, selector)?),
                    None => selected_product.map(str::to_owned),
                };
                match resolved_product {
                    Some(pid) => db.list_coordinator_threads(Some(&pid), include_closed, search, 500)?,
                    None => Vec::new(),
                }
            };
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
            let mut transcript = String::new();
            let mut last_session: Option<&str> = None;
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
                if last_session != Some(historical.session_id.as_str()) {
                    last_session = Some(&historical.session_id);
                    writeln!(transcript, "--- session {} ({driver}) ---", historical.session_id)?;
                }
                let timestamp = format_epoch_iso8601(i64::try_from(historical.created_at_ms / 1000).unwrap_or(0));
                writeln!(
                    transcript,
                    "[{timestamp}] [turn {}] {}: {text}",
                    historical.turn_uid,
                    role.unwrap_or(kind)
                )?;
                excerpts.push(
                    CoordinatorThreadExcerpt::builder()
                        .item_uid(&historical.item_uid)
                        .session_id(&historical.session_id)
                        .turn_uid(&historical.turn_uid)
                        .created_at_ms(historical.created_at_ms)
                        .driver(driver)
                        .kind(kind)
                        .maybe_role(role)
                        .build(),
                );
            }
            let truncated = page.next_cursor.is_some() || total_items > page.items.len();
            let fenced_text = if transcript.is_empty() {
                String::new()
            } else {
                render_coordinator_conversation_fence(&transcript)
            };
            Ok((
                CoordinatorThreadsOutcome::Show {
                    thread: Box::new(thread),
                    excerpts,
                    fenced_text,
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

            let (new_thread, thread_id, resolved_link) = if let Some(tid) = thread_id {
                let existing = db.resolve_coordinator_thread(tid)?;
                let resolved_link = if let Some(raw_link) = link {
                    Some(
                        resolve_link_target(
                            db,
                            raw_link,
                            explicit_product
                                .as_deref()
                                .or(Some(existing.primary_product_id.as_str())),
                        )?
                        .0,
                    )
                } else {
                    None
                };
                (None, existing.id, resolved_link)
            } else {
                let title = new_title.expect("validated above");
                let resolved_link = if let Some(raw_link) = link {
                    Some(resolve_link_target(
                        db,
                        raw_link,
                        explicit_product.as_deref().or(selected_product),
                    )?)
                } else {
                    None
                };
                let primary_product_id = explicit_product
                    .clone()
                    .or_else(|| resolved_link.as_ref().map(|(_, product)| product.clone()))
                    .or_else(|| selected_product.map(str::to_owned))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "product is required to create a new thread; pass --product <selector> or --link <id>"
                        )
                    })?;
                let id = format!("thr_manual_{}", &boss_engine_utils::token::generate_token()[..16]);
                let summary = CoordinatorThreadSummary::builder()
                    .id(&id)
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
                let link = resolved_link.map(|(link, _)| link);
                (Some(summary), id, link)
            };

            let turn_uid = match turn {
                Some(raw_turn) => Some(resolve_turn_uid(db, raw_turn, &live_turn)?),
                None => None,
            };

            let (thread, tagged_items, item_threads) = db.tag_coordinator_thread_cli(
                new_thread.as_ref(),
                &thread_id,
                resolved_link.as_ref(),
                turn_uid.as_deref(),
                "cli_manual",
                now_ms,
            )?;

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
            let existing = db.resolve_coordinator_thread(&thread_id)?;
            // Stored links first, so a link to a deleted item can still be removed.
            let resolved_link = match link {
                Some(raw_link) => Some(match db.match_coordinator_thread_link(&existing.id, raw_link)? {
                    Some(stored) => stored,
                    None => resolve_link_target(db, raw_link, Some(existing.primary_product_id.as_str()))?.0,
                }),
                None => None,
            };
            let turn_uid = match turn {
                Some(raw_turn) => Some(resolve_turn_uid(db, raw_turn, &live_turn)?),
                None => None,
            };
            let (thread, untagged_items, item_threads) =
                db.untag_coordinator_thread_cli(&existing.id, resolved_link.as_ref(), turn_uid.as_deref(), now_ms)?;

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

fn resolve_turn_uid(db: &WorkDb, raw: &str, live_turn: &LiveTurn) -> Result<String> {
    if raw.eq_ignore_ascii_case("current") {
        return match live_turn {
            LiveTurn::Snapshot { item_uids } => {
                if item_uids.is_empty() {
                    anyhow::bail!("no current coordinator turn is in progress");
                }
                db.coordinator_history_turn_uid_for_item_uids(item_uids)?
                    .ok_or_else(|| anyhow::anyhow!("the current coordinator turn is not archived yet; retry shortly"))
            }
            LiveTurn::Unavailable => anyhow::bail!(
                "cannot tell which turn is current: no live coordinator chat snapshot is available; \
                 pass an explicit turn uid (shown by `boss coordinator thread show`)"
            ),
        };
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
    let canonical = db.resolve_work_item_ref_strict(&scoped)?;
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

#[cfg(test)]
mod tests;
