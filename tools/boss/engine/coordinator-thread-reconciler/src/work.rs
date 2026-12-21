use super::*;
use boss_protocol::{OperatorQuestionStatus, ProjectStatus, TaskStatus, WorkItem};

/// Reconcile only the invalidated work items. Human questions can promote a
/// latent filing; hidden gatekeeper traffic never appears as an open question.
pub fn reconcile_work(db: &WorkDb, ids: &[String], now: i64) -> Result<Changes> {
    let mut changes = Changes::default();
    for id in ids {
        let Some(entity) = selectors::entity(db, id)? else {
            continue;
        };
        let mut threads = db.coordinator_threads_for_link(&entity.link)?;
        let questions = db.list_operator_questions(id)?;
        let open = questions.iter().any(|q| q.status == OperatorQuestionStatus::Open);
        if open && threads.is_empty() {
            let anchors = db.coordinator_latent_turns(&entity.link.target_id)?;
            if !anchors.is_empty() {
                let seed = entity.seed(
                    &format!("thr_followup_{}", entity.link.target_id),
                    Trigger::Followup,
                    now,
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
        let Some(snapshot) = work_snapshot(db, &entity.link.target_id)? else {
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
            if snapshot.terminal { "terminal" } else { "" },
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
            // background agent; the chat snapshot owns that lifecycle.
            let live_agents = db.coordinator_thread_has_live_agents(&thread.id)?;
            changes.threads.push(db.refresh_coordinator_thread_activity(
                &thread.id,
                None,
                snapshot.terminal && !live_agents,
                now,
            )?);
        }
    }
    changes.tags.extend(db.archive_coordinator_thread_notices()?);
    Ok(changes)
}

struct WorkSnapshot {
    terminal: bool,
    verb: &'static str,
    pr: Option<String>,
    completed_at: String,
}

fn work_snapshot(db: &WorkDb, id: &str) -> Result<Option<WorkSnapshot>> {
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
            WorkSnapshot {
                terminal: t.status.is_terminal() || deleted,
                verb: if deleted {
                    "was deleted"
                } else if archived {
                    "was archived"
                } else {
                    "finished"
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
                terminal: matches!(p.status, ProjectStatus::Done | ProjectStatus::Archived),
                verb: if archived { "was archived" } else { "finished" },
                pr: None,
                completed_at: p.updated_at,
            }
        }
        _ => return Ok(None),
    }))
}
