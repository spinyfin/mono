//! Deterministic thread attribution over pure chat snapshots and durable history.
//! No model calls, timers, SQLite handles, or application dependencies.
use anyhow::Result;
use boss_engine_coordinator_chat::{AttributionSnapshot, ImportedHistoryTurn, TurnKind, TurnSpan};
use boss_protocol::{
    CoordinatorChatAgentLaunchMode as LaunchMode, CoordinatorChatAgentStatus as AgentStatus,
    CoordinatorChatItemKind as ItemKind, CoordinatorChatItemThreadTags, CoordinatorChatMessageRole as Role,
    CoordinatorChatTurnOrigin as Origin, CoordinatorThreadCreationTrigger as Trigger, CoordinatorThreadLink as Link,
    CoordinatorThreadLinkKind as LinkKind, CoordinatorThreadStatus as ThreadStatus, CoordinatorThreadSummary as Thread,
};
use boss_work_db::{CoordinatorThreadRpc, WorkDb};
use std::collections::{BTreeMap, BTreeSet, HashMap};

mod completion;
mod filing;
mod grouping;
mod memo;
mod proof;
mod questions;
mod selectors;
mod topic;
mod work;
pub use completion::reconcile_completed_agents;
pub use grouping::{Combined, combine_duplicate_threads};
pub use memo::Reconciler;
pub use work::{reconcile_work, reconcile_work_with_notice_policy};

#[derive(Debug, Default)]
pub struct Changes {
    pub threads: Vec<Thread>,
    pub tags: Vec<CoordinatorChatItemThreadTags>,
    /// Threads combined into another one of `threads`.
    pub removed: Vec<String>,
}

impl Reconciler {
    /// Called after history persistence so every tag has a durable foreign key.
    /// Only turns that changed since the last successful pass are reprocessed, and
    /// only changed tags are returned. Replaying snapshots is safe: stable ids and
    /// transactional unions preserve earlier links, manually edited titles and user
    /// closures.
    pub fn reconcile(
        &mut self,
        db: &WorkDb,
        generation: &str,
        snapshot: &AttributionSnapshot,
        history: &[ImportedHistoryTurn],
        now: i64,
        provenance_notices: bool,
    ) -> Result<Changes> {
        let observations = db.coordinator_thread_rpcs(generation)?;
        let mut updated = BTreeMap::new();
        let mut item_ids = BTreeSet::new();
        let mut work_ids = BTreeSet::new();
        for thread in db.clear_stale_coordinator_thread_agent_activity(generation, now)? {
            updated.insert(thread.id.clone(), thread);
        }
        let per_request = self.resolve_on_filing;
        if per_request {
            // Before anything is tracked, so threads work alone holds open are
            // taken in first.
            for thread in db.settle_coordinator_threads(now)? {
                updated.insert(thread.id.clone(), thread);
            }
        }
        // Committed only once the whole pass succeeds, so a failure is retried.
        let mut reconciled = Vec::new();
        let mut history_by_item = HashMap::new();
        for (index, turn) in history.iter().enumerate() {
            for item in &turn.items {
                history_by_item.entry(item.item_id.as_str()).or_insert(index);
            }
        }
        for span in &snapshot.turns {
            let Some(turn) = span
                .item_ids
                .iter()
                .filter_map(|id| history_by_item.get(id.as_str()).copied())
                .min()
                .map(|index| &history[index])
            else {
                continue;
            };
            let owner = owner_text(turn);
            let seen = memo::fingerprint(span, turn, snapshot, &observations);
            if self.turns.get(&turn.turn_uid) == Some(&seen) {
                continue;
            }
            reconciled.push((turn.turn_uid.clone(), seen));
            let activity_at = i64::try_from(turn.started_at_ms)?;
            // Keyed by id: every later step writes once per target thread, so a
            // saved thread must replace its entry rather than add another one.
            let mut attached = by_id(db.coordinator_turn_threads(&turn.turn_uid)?);
            let own_kickoffs: BTreeSet<String> = db
                .coordinator_turn_kickoff_thread_ids(&turn.turn_uid)?
                .into_iter()
                .collect();
            // Threads the owner's own words put this turn in.
            let mut mentioned = BTreeSet::new();
            let mut latent = Vec::new();
            // Wait for the whole root turn before reading what it filed.
            let filed = if span.completed {
                filing::filed(db, &span.turn_id, snapshot, &observations)?
            } else {
                BTreeMap::new()
            };
            if span.kind == TurnKind::Operator {
                let entities = selectors::owner_mentions(db, turn)?;
                let count = entities.len();
                for entity in entities {
                    let mention = if per_request {
                        filing::mention(
                            db,
                            &entity,
                            &turn.turn_uid,
                            filing::MentionTurn {
                                completed: span.completed,
                                mentions: count,
                                filing: !filed.is_empty(),
                                discussing: questions::owner_discussing(turn),
                                activity_at,
                            },
                            &owner,
                        )?
                    } else {
                        legacy_mention(db, &entity, &turn.turn_uid, activity_at, &owner)?
                    };
                    let Some(mention) = mention else {
                        continue;
                    };
                    item_ids.extend(db.coordinator_turn_item_ids(&mention.anchors)?);
                    for mut seed in mention.seeds {
                        // Storage unions these with what the thread already holds.
                        // It may redirect to the project's open thread, which must
                        // not inherit this one's other links.
                        seed.links = vec![entity.link.clone()];
                        let saved = db.reconcile_coordinator_thread(
                            &seed,
                            &mention.anchors,
                            "engine_selector",
                            mention.reopen,
                        )?;
                        if mention.promoted && per_request {
                            db.acknowledge_coordinator_thread_filings(&saved.id)?;
                        }
                        mentioned.insert(saved.id.clone());
                        attached.insert(saved.id.clone(), saved);
                    }
                }
            }

            // A report turn belongs to its sender's conversation before anything it
            // starts or files is placed. Only an open thread can take new work;
            // closed ones are still tagged below.
            let mut senders = by_id(sender_threads(db, generation, span, snapshot)?);
            let mut joined = BTreeSet::new();
            if self.topic_grouping {
                senders.retain(|id, thread| {
                    let open = matches!(thread.status, ThreadStatus::Active | ThreadStatus::Reported);
                    if open {
                        joined.insert(id.clone());
                        attached.insert(id.clone(), thread.clone());
                    }
                    !open
                });
            }

            work_ids.extend(filed.keys().cloned());
            if per_request && !filed.is_empty() {
                let ids = filed.keys().cloned().collect::<Vec<_>>();
                db.record_coordinator_latent_work(&turn.turn_uid, &ids)?;
                let mut conversation = attached.clone();
                if self.topic_grouping {
                    conversation.extend(by_id(db.coordinator_turn_topic_threads(&turn.turn_uid)?));
                }
                for saved in filing::attach(db, &turn.turn_uid, &filed, conversation, activity_at, &owner)? {
                    attached.insert(saved.id.clone(), saved);
                }
            } else if !filed.is_empty() {
                let shared_project = filed
                    .values()
                    .next()
                    .and_then(|f| f.entity.project.clone())
                    .filter(|project| filed.values().all(|f| f.entity.project.as_ref() == Some(project)));
                let batch = filed.len() > 1 && shared_project.is_none();
                let preexisting: BTreeSet<String> = attached
                    .keys()
                    .filter(|id| joined.contains(*id) || !own_kickoffs.contains(*id))
                    .cloned()
                    .collect();
                for found in filed.values() {
                    let entity = &found.entity;
                    if !found.deliberate && (batch || !found.kickoff) {
                        latent.push(entity.link.target_id.clone());
                        continue;
                    }
                    let own = db.coordinator_threads_for_link(&entity.link)?;
                    let reusable = attached
                        .values()
                        .filter(|thread| preexisting.contains(&thread.id) || shares_project(thread, entity))
                        .cloned()
                        .collect::<Vec<_>>();
                    let seeds = if !reusable.is_empty() {
                        reusable
                    } else if !own.is_empty() {
                        own
                    } else {
                        vec![entity.seed(
                            &format!("thr_work_{}", entity.link.target_id),
                            Trigger::WorkItem,
                            activity_at,
                            &owner,
                        )]
                    };
                    for mut seed in seeds {
                        // Only a new seed carries the entity's project: giving it
                        // to an existing thread could redirect the link into that
                        // project's thread. Passing only the new link keeps a
                        // redirect from copying the other links.
                        seed.links = vec![entity.link.clone()];
                        let saved = db.reconcile_coordinator_thread(
                            &seed,
                            std::slice::from_ref(&turn.turn_uid),
                            "engine_work_item",
                            false,
                        )?;
                        attached.insert(saved.id.clone(), saved);
                    }
                }
                if !latent.is_empty() {
                    db.record_coordinator_latent_work(&turn.turn_uid, &latent)?;
                }
            }

            let agents = snapshot
                .subagents
                .iter()
                .filter(|a| {
                    a.launch_turn_id.as_ref() == Some(&span.turn_id)
                        && a.launch_mode != LaunchMode::Foreground
                        && a.parent_session_id.is_none()
                })
                .collect::<Vec<_>>();
            let launches = snapshot
                .background_launches
                .iter()
                .filter(|a| a.launch_turn_id.as_ref() == Some(&span.turn_id))
                .collect::<Vec<_>>();
            if !agents.is_empty() || !launches.is_empty() {
                let links = agents
                    .iter()
                    .map(|a| subagent_link(generation, &a.session_id))
                    .chain(launches.iter().map(|a| subagent_link(generation, &a.tool_call_id)))
                    .collect::<Vec<_>>();
                if attached.is_empty() {
                    for link in &links {
                        attached.extend(by_id(db.coordinator_thread_candidates(link)?));
                    }
                }
                if attached.is_empty()
                    && let Some((product, source)) = db.coordinator_turn_product(&turn.turn_uid)?
                {
                    let fallback = agents
                        .first()
                        .filter(|a| !a.name.trim().is_empty())
                        .map_or("Background work", |a| a.name.as_str());
                    let (title, title_source) = topic::named(&owner, fallback);
                    let seed = Thread::builder()
                        .id(format!("thr_agent_{generation}_{}", span.turn_id))
                        .primary_product_id(product)
                        .product_source(if source == "selected_product" {
                            "ambient_selection"
                        } else {
                            &source
                        })
                        .title(title)
                        .title_source(title_source)
                        .creation_trigger(Trigger::Subagent)
                        .created_at(activity_at)
                        .updated_at(activity_at)
                        .last_activity_at(activity_at)
                        .build();
                    attached.insert(seed.id.clone(), seed);
                }
                // New agent work the owner asked for reopens the conversation.
                let reopen = per_request && span.kind == TurnKind::Operator;
                for mut seed in std::mem::take(&mut attached).into_values() {
                    seed.links = links.clone();
                    let saved = db.reconcile_coordinator_thread(
                        &seed,
                        std::slice::from_ref(&turn.turn_uid),
                        "engine_subagent",
                        reopen,
                    )?;
                    attached.insert(saved.id.clone(), saved);
                }
                if per_request {
                    let ids = attached.keys().cloned().collect::<Vec<_>>();
                    db.record_coordinator_thread_agent_launch(&ids, activity_at)?;
                }
            }

            // Filings that start nothing open no thread, but when the turn is
            // already part of a conversation they belong to it. This runs after
            // the turn's agents so the order they were recorded in is irrelevant.
            if self.topic_grouping && !latent.is_empty() {
                let mut topics = by_id(db.coordinator_turn_topic_threads(&turn.turn_uid)?);
                topics.extend(
                    attached
                        .iter()
                        .filter(|(id, _)| mentioned.contains(*id) || joined.contains(*id))
                        .map(|(id, thread)| (id.clone(), thread.clone())),
                );
                for mut seed in topics.into_values() {
                    seed.links = latent.iter().map(|id| work_item_link(id)).collect();
                    let saved = db.reconcile_coordinator_thread(
                        &seed,
                        std::slice::from_ref(&turn.turn_uid),
                        "engine_work_item",
                        false,
                    )?;
                    attached.insert(saved.id.clone(), saved);
                }
            }

            // Without topic grouping the sender's thread is only tagged, after the
            // turn's own work and agents have been placed.
            attached.extend(senders);
            // Exchange facts are recorded whether or not per-request filing
            // resolution is on: the pane's waiting state reads them in both
            // modes. Only tracking and settling are gated by the switch.
            let operator = span.kind == TurnKind::Operator;
            let asks = span.completed && questions::asks_owner(turn);
            if span.completed && (operator || asks) {
                db.record_coordinator_turn_exchange(&turn.turn_uid, operator, asks)?;
            }
            if per_request {
                db.track_coordinator_threads(&attached.keys().cloned().collect::<Vec<_>>())?;
            }
            for mut seed in attached.into_values() {
                work_ids.extend(
                    seed.links
                        .iter()
                        .filter(|link| link.target_kind != LinkKind::Subagent)
                        .map(|link| link.target_id.clone()),
                );
                seed.last_activity_at = seed.last_activity_at.max(activity_at);
                // Tagging adds no links, including when storage redirects it.
                seed.links.clear();
                let mut saved =
                    db.reconcile_coordinator_thread(&seed, std::slice::from_ref(&turn.turn_uid), "engine_turn", false)?;
                let running = running_agents_line(generation, snapshot, &saved);
                let reported = span.completed
                    && matches!(span.origin, Some(Origin::TaskNotification | Origin::Peer))
                    && running.is_none();
                let line = if running.is_some() {
                    running
                } else if reported {
                    Some("Result reported in chat".into())
                } else {
                    // Clears a finished agent's caption but keeps a reported one.
                    Some(String::new())
                };
                saved = db.refresh_coordinator_thread_activity(&saved.id, line.as_deref(), reported, activity_at)?;
                updated.insert(saved.id.clone(), saved);
                item_ids.extend(turn.items.iter().map(|i| i.item_uid.clone()));
            }
        }
        let mut removed = Vec::new();
        if self.topic_grouping && !updated.is_empty() {
            let combined = combine_duplicate_threads(db, now)?;
            for thread in combined.threads {
                // Only the snapshot knows how many agents the result has.
                let line = running_agents_line(generation, snapshot, &thread).unwrap_or_default();
                let thread =
                    db.refresh_coordinator_thread_activity(&thread.id, Some(&line), false, thread.last_activity_at)?;
                updated.insert(thread.id.clone(), thread);
            }
            for id in &combined.removed {
                updated.remove(id);
            }
            removed = combined.removed;
            item_ids.extend(combined.item_uids);
        }
        // Include backfilled latent turns in the push, not just the current span.
        let mut tags = db.coordinator_chat_item_thread_tags(&item_ids.into_iter().collect::<Vec<_>>())?;
        let notices = db.archive_coordinator_thread_notices()?;
        for tag in &notices {
            for id in &tag.thread_ids {
                if let Some(thread) = db.get_coordinator_thread(id)? {
                    work_ids.extend(
                        thread
                            .links
                            .iter()
                            .filter(|link| link.target_kind != LinkKind::Subagent)
                            .map(|link| link.target_id.clone()),
                    );
                }
            }
        }
        tags.extend(notices);
        let work = reconcile_work_with_notice_policy(
            db,
            &work_ids.into_iter().collect::<Vec<_>>(),
            now,
            provenance_notices,
            per_request,
        )?;
        tags.extend(work.tags);
        for thread in work.threads {
            updated.insert(thread.id.clone(), thread);
        }
        // Last, so a request filed in this pass is only ever published resolved.
        if per_request {
            for thread in db.settle_coordinator_threads(now)? {
                updated.insert(thread.id.clone(), thread);
            }
        }
        self.turns.extend(reconciled);
        tags.retain(|tag| {
            self.tags.insert(tag.item_uid.clone(), tag.thread_ids.clone()).as_ref() != Some(&tag.thread_ids)
        });
        Ok(Changes {
            threads: updated.into_values().collect(),
            tags,
            removed,
        })
    }
}

/// Behaviour with `coordinator_thread_per_request` off: every thread about the
/// item takes the turn and reopens, promoting latent filings.
fn legacy_mention(
    db: &WorkDb,
    entity: &selectors::Entity,
    turn_uid: &str,
    activity_at: i64,
    owner: &str,
) -> Result<Option<filing::Mention>> {
    let candidates = db.coordinator_thread_candidates(&entity.link)?;
    let mut anchors = db.coordinator_latent_turns(&entity.link.target_id)?;
    if candidates.is_empty() && anchors.is_empty() {
        return Ok(None);
    }
    anchors.push(turn_uid.to_owned());
    let seeds = if candidates.is_empty() {
        vec![entity.seed(
            &format!("thr_followup_{}", entity.link.target_id),
            Trigger::Followup,
            activity_at,
            owner,
        )]
    } else {
        candidates
    };
    Ok(Some(filing::Mention {
        seeds,
        anchors,
        reopen: true,
        promoted: false,
    }))
}

/// The owner's full text for this turn. Naming must not use the 400-character
/// excerpt: it has already collapsed line breaks and may end mid-word.
fn owner_text(turn: &ImportedHistoryTurn) -> String {
    turn.items
        .iter()
        .filter_map(|item| match &item.item.kind {
            ItemKind::Message(message) if message.role == Role::Operator => Some(message.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn by_id(threads: Vec<Thread>) -> BTreeMap<String, Thread> {
    threads.into_iter().map(|thread| (thread.id.clone(), thread)).collect()
}

fn shares_project(thread: &Thread, entity: &selectors::Entity) -> bool {
    let Some(project) = entity.project.as_ref() else {
        return false;
    };
    thread.primary_project_id.as_ref() == Some(project)
        || thread
            .links
            .iter()
            .any(|link| link.target_kind == LinkKind::Project && link.target_id == *project)
}

/// Caption for the thread's running agents, or `None` when none is running.
fn running_agents_line(generation: &str, snapshot: &AttributionSnapshot, thread: &Thread) -> Option<String> {
    let running = snapshot
        .subagents
        .iter()
        .filter(|agent| matches!(agent.status, AgentStatus::Running | AgentStatus::Unknown))
        .filter(|agent| thread.links.contains(&subagent_link(generation, &agent.session_id)))
        .collect::<Vec<_>>();
    match running.as_slice() {
        [] => None,
        [agent] if agent.name.trim().is_empty() => Some("Agent running".into()),
        [agent] => Some(format!("Agent running · {}", agent.name.trim())),
        agents => Some(format!("{} agents running", agents.len())),
    }
}

/// Threads of the agents a report turn is from. Peer reports may contain more
/// than one sender, and notification metadata is matched by token rather than
/// substring.
fn sender_threads(
    db: &WorkDb,
    generation: &str,
    span: &TurnSpan,
    snapshot: &AttributionSnapshot,
) -> Result<Vec<Thread>> {
    if !matches!(span.origin, Some(Origin::TaskNotification | Origin::Peer)) {
        return Ok(Vec::new());
    }
    let mut senders = span
        .peer_senders
        .iter()
        .map(|(_, sender)| sender.clone())
        .collect::<BTreeSet<_>>();
    senders.extend(span.peer_sender_session_id.clone());
    if let Some(detail) = &span.origin_detail {
        for agent in &snapshot.subagents {
            if selectors::contains_token(detail, &agent.session_id) {
                senders.insert(agent.session_id.clone());
            }
        }
        for launch in &snapshot.background_launches {
            if selectors::contains_token(detail, &launch.tool_call_id) {
                senders.insert(launch.tool_call_id.clone());
            }
        }
    }
    let mut threads = Vec::new();
    for sender in senders {
        threads.extend(db.coordinator_thread_candidates(&subagent_link(generation, &sender))?);
    }
    Ok(threads)
}

fn work_item_link(id: &str) -> Link {
    Link {
        target_kind: LinkKind::WorkItem,
        target_id: id.into(),
        product_id: None,
    }
}

fn subagent_link(generation: &str, session: &str) -> Link {
    Link {
        target_kind: LinkKind::Subagent,
        target_id: format!("{generation}:{session}"),
        product_id: None,
    }
}

#[cfg(test)]
mod tests;
