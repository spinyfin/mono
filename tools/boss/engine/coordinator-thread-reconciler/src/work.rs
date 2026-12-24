use super::*;
use boss_protocol::{OperatorQuestionStatus, ProjectStatus, TaskStatus, WorkItem};

/// Reconcile only the invalidated work items. Human questions can promote a
/// latent filing; hidden gatekeeper traffic never appears as an open question.
pub fn reconcile_work(db: &WorkDb, ids: &[String], now: i64) -> Result<Changes> {
    reconcile_work_with_notice_policy(db, ids, now, true, false)
}

pub fn reconcile_work_with_notice_policy(
    db: &WorkDb,
    ids: &[String],
    now: i64,
    provenance_notices: bool,
    per_request: bool,
) -> Result<Changes> {
    let mut changes = Changes::default();
    for id in ids {
        let Some(entity) = selectors::entity(db, id)? else {
            continue;
        };
        // A filed item's thread is already resolved; it still keeps the history.
        let mut threads = if per_request {
            let mut all = db.coordinator_thread_candidates(&entity.link)?;
            all.retain(|thread| thread.status != ThreadStatus::Closed);
            all
        } else {
            db.coordinator_threads_for_link(&entity.link)?
        };
        let questions = db.list_operator_questions(id)?;
        let open = questions.iter().any(|q| q.status == OperatorQuestionStatus::Open);
        if open && threads.is_empty() && !per_request {
            let anchors = db.coordinator_latent_turns(&entity.link.target_id)?;
            if !anchors.is_empty() {
                // The question may only be visible after the work item was
                // filed. Name the thread from the owner turn that filed it,
                // keeping the work-item name as the fallback. Use the full
                // stored operator message: `owner_excerpt` has collapsed line
                // breaks and may be clipped at the history cap.
                let owner = anchors
                    .first()
                    .and_then(|turn| db.coordinator_turn_owner_text(turn).ok())
                    .unwrap_or_default();
                let seed = entity.seed(
                    &format!("thr_followup_{}", entity.link.target_id),
                    Trigger::Followup,
                    now,
                    &owner,
                );
                threads.push(db.reconcile_coordinator_thread(&seed, &anchors, "engine_selector", false)?);
                changes
                    .tags
                    .extend(db.coordinator_chat_item_thread_tags(&db.coordinator_turn_item_ids(&anchors)?)?);
            }
        }
        if threads.is_empty() {
            continue;
        }
        let thread_ids = threads.iter().map(|t| t.id.clone()).collect::<Vec<_>>();
        let label = entity.short_id.as_ref().and_then(|short| {
            db.get_product(&entity.product)
                .ok()
                .flatten()
                .map(|product| format!("{}/{short}", product.slug))
        });
        let link = label.as_ref().map_or_else(
            || entity.name.clone(),
            |label| format!("[{label}](boss-work-item://reveal/{label})"),
        );
        let Some(snapshot) = work_snapshot(db, &entity.link.target_id, provenance_notices)? else {
            continue;
        };
        let suffix = snapshot
            .pr
            .map(|url| format!(" · [Pull request]({url})"))
            .unwrap_or_default();
        // Stored in whole seconds, so round up to keep a same-second completion.
        let completed_at_ms = snapshot.completed_at.parse::<i64>().ok().map(|secs| secs * 1000 + 999);
        db.queue_coordinator_thread_notice(
            &format!("work:{}", entity.link.target_id),
            if snapshot.terminal && !(provenance_notices && snapshot.automatic_revision) {
                "terminal"
            } else {
                ""
            },
            &format!("{link} {}{suffix}.", snapshot.verb),
            completed_at_ms.map(|at| (entity.link.target_id.as_str(), at)),
            &thread_ids,
            now,
        )?;
        for question in questions {
            let is_open = question.status == OperatorQuestionStatus::Open;
            db.queue_coordinator_thread_notice(
                &format!("question:{}", question.question.id),
                if is_open { "open" } else { "" },
                &format!("{link} needs attention · question open."),
                None,
                &thread_ids,
                now,
            )?;
        }
        for thread in threads {
            // Work completion must not finish a thread that also has a live
            // background agent; the chat snapshot owns that lifecycle. Under
            // per-request, work state never drives listed/reported either.
            let live_agents = db.coordinator_thread_has_live_agents(&thread.id)?;
            changes.threads.push(db.refresh_coordinator_thread_activity(
                &thread.id,
                None,
                snapshot.terminal && !live_agents && !per_request,
                now,
            )?);
        }
    }
    changes.tags.extend(db.archive_coordinator_thread_notices()?);
    Ok(changes)
}

struct WorkSnapshot {
    terminal: bool,
    automatic_revision: bool,
    verb: String,
    pr: Option<String>,
    completed_at: String,
}

fn actor_label(actor: &str) -> &str {
    match actor {
        "human" => "the owner",
        "boss" | "coordinator" | "bg_coordinator" => "the coordinator",
        "boothby" => "Boothby",
        "engine" | "progression" => "Boss",
        other => other,
    }
}

fn is_deliberate_delete_actor(actor: &str) -> bool {
    matches!(actor, "human" | "boss" | "coordinator" | "bg_coordinator" | "boothby")
}

fn work_snapshot(db: &WorkDb, id: &str, provenance_notices: bool) -> Result<Option<WorkSnapshot>> {
    let item = match db.get_work_item(id) {
        Ok(item) => item,
        Err(_) => match db.get_task_including_deleted(id)? {
            Some(task) if task.deleted_at.is_some() => WorkItem::Task(task),
            _ => return Ok(None),
        },
    };
    Ok(Some(match item {
        WorkItem::Task(t) | WorkItem::Chore(t) => {
            let deleted = t.deleted_at.is_some();
            let archived = t.status == TaskStatus::Archived && !deleted;
            let actor = actor_label(t.last_status_actor.as_str());
            let description = if t.status == TaskStatus::Archived || deleted {
                let action = if deleted && is_deliberate_delete_actor(t.last_status_actor.as_str()) {
                    "deleted"
                } else {
                    "archived"
                };
                let reason = t
                    .archived_reason
                    .as_deref()
                    .map(|reason| reason.trim().trim_end_matches('.').trim())
                    .filter(|reason| !reason.is_empty());
                format!(
                    "was {action} by {actor}{}",
                    reason.map(|reason| format!(": {reason}")).unwrap_or_default()
                )
            } else {
                "finished".to_owned()
            };
            WorkSnapshot {
                automatic_revision: boss_protocol::AUTOMATIC_REVISION_PREFIXES
                    .iter()
                    .any(|prefix| t.created_via.starts_with(prefix)),
                terminal: t.status.is_terminal() || deleted,
                verb: if provenance_notices {
                    description
                } else if deleted {
                    "was deleted".to_owned()
                } else if archived {
                    "was archived".to_owned()
                } else {
                    "finished".to_owned()
                },
                pr: t.pr_url,
                completed_at: if deleted {
                    t.deleted_at.unwrap_or(t.updated_at)
                } else {
                    t.completed_at.unwrap_or(t.updated_at)
                },
            }
        }
        WorkItem::Project(p) => {
            let archived = p.status == ProjectStatus::Archived;
            WorkSnapshot {
                automatic_revision: false,
                verb: if archived && provenance_notices {
                    format!("was archived by {}", actor_label(p.last_status_actor.as_str()))
                } else if archived {
                    "was archived".to_owned()
                } else {
                    "finished".to_owned()
                },
                terminal: matches!(p.status, ProjectStatus::Done | ProjectStatus::Archived),

                pr: None,
                completed_at: p.updated_at,
            }
        }
        _ => return Ok(None),
    }))
}
