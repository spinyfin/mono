//! Trigger-3 runtime glue: promote sustained project coordination after each
//! archive, give semantic threads their canonical project, and keep the
//! retroactive backfill tags and live badges in step.
use super::*;
use boss_coordinator_thread_reconciler::Changes;
use boss_protocol::{CoordinatorThreadCreationTrigger, CoordinatorThreadLinkKind, CoordinatorThreadSummary};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn enabled(state: &ServerState) -> bool {
    coordinator_threads::enabled(state)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_ONGOING_EFFORT_THREADS_FLAG)
        && state
            .feature_flags
            .is_enabled(boss_feature_flags::COORDINATOR_PERSISTENT_HISTORY_FLAG)
}

/// Run deterministic promotion for the turns just archived, then finish any
/// ongoing thread that gained a project link. Returns the thread/tag changes
/// to publish with the rest of the archive pass.
pub(super) fn reconcile_after_archive(
    state: &ServerState,
    turn_uids: &[String],
    changed_threads: &[CoordinatorThreadSummary],
    now_ms: i64,
) -> Result<Changes> {
    if !enabled(state) {
        return Ok(Changes::default());
    }
    let db = &state.work_db;
    let mut threads: BTreeMap<String, CoordinatorThreadSummary> = BTreeMap::new();
    let mut item_uids: BTreeSet<String> = BTreeSet::new();
    let mut removed: BTreeSet<String> = BTreeSet::new();

    for promotion in db.promote_ongoing_effort_turns(turn_uids, now_ms)? {
        item_uids.extend(promotion.item_uids);
        threads.insert(promotion.thread.id.clone(), promotion.thread);
    }

    for changed in changed_threads {
        if changed.creation_trigger != CoordinatorThreadCreationTrigger::OngoingEffort {
            continue;
        }
        let Some(mut thread) = db.get_coordinator_thread(&changed.id)? else {
            continue;
        };
        let projects: BTreeSet<String> = thread
            .links
            .iter()
            .filter(|link| link.target_kind == CoordinatorThreadLinkKind::Project)
            .map(|link| link.target_id.clone())
            .collect();
        if thread.primary_project_id.is_none()
            && projects.len() == 1
            && let Some(project) = projects.first()
        {
            let (adopted, retired, moved) = db.adopt_ongoing_effort_project(&thread.id, project, now_ms)?;
            if let Some(retired) = retired {
                removed.insert(retired);
            }
            item_uids.extend(moved);
            thread = adopted;
        }
        item_uids.extend(db.backfill_new_coordinator_effort_links(&thread.id, now_ms)?);
        threads.insert(thread.id.clone(), thread);
    }

    threads.retain(|id, _| !removed.contains(id));
    let tags = db.coordinator_chat_item_thread_tags(&item_uids.into_iter().collect::<Vec<_>>())?;
    Ok(Changes {
        threads: threads.into_values().collect(),
        tags,
        removed: removed.into_iter().collect(),
    })
}
