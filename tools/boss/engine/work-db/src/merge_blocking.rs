//! Engine-derived merge-blocking state for PR cards.
//!
//! Reconciles GitHub mergeability (`pr_mergeable_state`), Trunk merge-queue
//! intents (`trunk_merge_intents`), standing merge requests (`merge_intents`),
//! and active conflict resolutions (`conflict_resolutions` / in-progress
//! revisions) into a single plain-language `MergeBlockingState` on `Task`.
//! Clients render it directly without re-deriving from raw engine states.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    MERGE_INTENT_ACTIVE, MERGE_INTENT_INVALIDATED, MERGE_INTENT_LAPSED, MERGE_INTENT_NEEDS_REVIEW,
    MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE, MergeBlockingState, Task, TaskKind,
};
use rusqlite::{Connection, params_from_iter};

use crate::merge_conflict_merging::RESOLVING_MERGE_CONFLICT;
use crate::trunk_merge_intents::{TRUNK_INTENT_SUBMIT_FAILED, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT};
use crate::{Result, collect_rows};

fn sql_placeholders(count: usize) -> String {
    vec!["?"; count].join(",")
}

/// Latest relevant Trunk merge intent row for a card's current PR.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TrunkIntentSummary {
    pub status: String,
    pub last_trunk_state: Option<String>,
}

/// Per-task signals loaded from side tables in batch.
#[derive(Debug, Default)]
pub(crate) struct MergeBlockingSignals {
    pub trunk_intent: Option<TrunkIntentSummary>,
    pub has_active_conflict_resolution: bool,
    pub has_github_ci_eviction: bool,
}

/// Attach `merge_blocking_state` to every non-revision, non-terminal PR-bearing
/// task and chore. Errors are non-fatal (logged and ignored, leaving the field
/// `None`).
pub(crate) fn attach(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let candidates: Vec<(&str, &str)> = tasks
        .iter()
        .chain(chores.iter())
        .filter(|task| task.kind != TaskKind::Revision && !task.status.is_terminal())
        .filter_map(|task| task.pr_url.as_deref().map(|pr| (task.id.as_str(), pr)))
        .collect();
    if candidates.is_empty() {
        return;
    }

    let signals = match load_signals(conn, &candidates) {
        Ok(signals) => signals,
        Err(err) => {
            tracing::warn!(?err, "{caller}: failed to attach merge_blocking_state; ignoring");
            return;
        }
    };

    for task in tasks.iter_mut().chain(chores.iter_mut()) {
        if task.kind == TaskKind::Revision || task.status.is_terminal() || task.pr_url.is_none() {
            task.merge_blocking_state = None;
            continue;
        }
        let sig = signals.get(&task.id);
        task.merge_blocking_state = resolve(task, sig);
    }
}

fn load_signals(conn: &Connection, candidates: &[(&str, &str)]) -> Result<HashMap<String, MergeBlockingSignals>> {
    let ids: Vec<&str> = candidates.iter().map(|(id, _)| *id).collect();
    let pr_by_id: HashMap<&str, &str> = candidates.iter().copied().collect();
    let placeholders = sql_placeholders(ids.len());

    let mut result: HashMap<String, MergeBlockingSignals> = HashMap::new();

    // 1. Latest Trunk merge intent per work_item_id matching the current PR.
    //    Active rows take precedence over terminal ones; among terminal ones,
    //    most recently inserted wins.
    let trunk_sql = format!(
        "SELECT work_item_id, pr_url, status, last_trunk_state
         FROM trunk_merge_intents
         WHERE work_item_id IN ({placeholders})
         ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, rowid DESC"
    );
    let mut stmt = conn.prepare(&trunk_sql)?;
    let trunk_rows = collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?)?;
    for (work_item_id, pr_url, status, last_trunk_state) in trunk_rows {
        if pr_by_id.get(work_item_id.as_str()).copied() != Some(pr_url.as_str()) {
            continue;
        }
        let entry = result.entry(work_item_id).or_default();
        if entry.trunk_intent.is_none() {
            entry.trunk_intent = Some(TrunkIntentSummary {
                status,
                last_trunk_state,
            });
        }
    }

    // 2. Active conflict-resolution attempts (pending/running) whose revision
    //    is not deleted or terminal/blocked.
    let conflict_sql = format!(
        "SELECT DISTINCT cr.work_item_id
         FROM conflict_resolutions cr
         LEFT JOIN tasks rt ON rt.id = cr.revision_task_id
         WHERE cr.work_item_id IN ({placeholders})
           AND cr.status IN ('pending', 'running')
           AND (cr.revision_task_id IS NULL OR (rt.deleted_at IS NULL AND rt.status IN ('todo', 'active')))"
    );
    let mut stmt = conn.prepare(&conflict_sql)?;
    let resolving_ids: HashSet<String> =
        collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| row.get::<_, String>(0))?)?
            .into_iter()
            .collect();
    for id in resolving_ids {
        result.entry(id).or_default().has_active_conflict_resolution = true;
    }

    // 3. Standing merge_intents waiting on a CI fix after a GitHub merge-queue
    //    `failed_checks` eviction.
    let gh_eviction_sql = format!(
        "SELECT work_item_id
         FROM merge_intents
         WHERE work_item_id IN ({placeholders})
           AND status = '{MERGE_INTENT_ACTIVE}'
           AND fix_owed_since IS NOT NULL"
    );
    let mut stmt = conn.prepare(&gh_eviction_sql)?;
    let evicted_ids: HashSet<String> =
        collect_rows(stmt.query_map(params_from_iter(ids.iter().copied()), |row| row.get::<_, String>(0))?)?
            .into_iter()
            .collect();
    for id in evicted_ids {
        result.entry(id).or_default().has_github_ci_eviction = true;
    }

    Ok(result)
}

/// Pure state-to-card mapping for merge-blocking states.
pub(crate) fn resolve(task: &Task, signals: Option<&MergeBlockingSignals>) -> Option<MergeBlockingState> {
    if task.kind == TaskKind::Revision || task.status.is_terminal() || task.pr_url.is_none() {
        return None;
    }

    let trunk_intent = signals.and_then(|s| s.trunk_intent.as_ref());
    let has_active_trunk_intent = trunk_intent.is_some_and(|i| i.status == "active");
    let has_active_conflict_resolution = signals.is_some_and(|s| s.has_active_conflict_resolution);
    let has_github_ci_eviction = signals.is_some_and(|s| s.has_github_ci_eviction);

    let is_pr_conflicting = task.pr_mergeable_state.as_deref() == Some("conflicting");
    let is_conflict_blocked = task.blocked_reason.as_deref() == Some("merge_conflict");
    let is_trunk_conflict = has_active_trunk_intent
        && trunk_intent.and_then(|i| i.last_trunk_state.as_deref()) == Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT);

    // 1. Boss is already resolving the conflict (running or queued).
    let is_resolving_conflict = task.merge_queue_state.as_deref() == Some(RESOLVING_MERGE_CONFLICT)
        || (has_active_conflict_resolution && (is_pr_conflicting || is_conflict_blocked || is_trunk_conflict))
        || (is_conflict_blocked && task.has_in_progress_revision && !task.in_revision_blocked_only);
    if is_resolving_conflict {
        return Some(MergeBlockingState {
            kind: "resolving_conflict".to_owned(),
            badge_label: "Resolving conflict".to_owned(),
            status_line: "Resolving merge conflict".to_owned(),
            tooltip: "Boss is resolving a merge conflict on this pull request.".to_owned(),
        });
    }

    // 2. Trunk merge queue rejection / eviction states.
    if let Some(trunk) = trunk_intent {
        if trunk.status == "active" {
            match trunk.last_trunk_state.as_deref() {
                Some(TRUNK_INTENT_SUPERSEDED_BY_CONFLICT) => {
                    return Some(queue_rejected_conflict());
                }
                Some("failed" | "pending_failure") => {
                    if is_pr_conflicting || is_conflict_blocked {
                        return Some(queue_rejected_conflict());
                    }
                    return Some(queue_rejected_ci());
                }
                Some(TRUNK_INTENT_SUBMIT_FAILED) => {
                    return Some(MergeBlockingState {
                        kind: "queue_rejected".to_owned(),
                        badge_label: "Queue rejected".to_owned(),
                        status_line: "Merge queue submission failed".to_owned(),
                        tooltip: "Submitting this pull request to the merge queue failed.".to_owned(),
                    });
                }
                _ => {}
            }
        } else if trunk.status == "base_branch_mismatch" {
            return Some(MergeBlockingState {
                kind: "queue_rejected".to_owned(),
                badge_label: "Queue rejected".to_owned(),
                status_line: "Merge queue rejected: pull request targets the wrong branch".to_owned(),
                tooltip: "The merge queue rejected this pull request because its base branch does not match the queue target.".to_owned(),
            });
        } else if trunk.status == "exhausted" {
            return Some(MergeBlockingState {
                kind: "queue_rejected".to_owned(),
                badge_label: "Queue rejected".to_owned(),
                status_line: "Merge queue rejected; automatic retries exhausted".to_owned(),
                tooltip: "The merge queue rejected this pull request and automatic retries are exhausted.".to_owned(),
            });
        }
    }

    // 3. GitHub merge queue eviction for failing checks (`fix_owed_since` set).
    if has_github_ci_eviction {
        return Some(queue_rejected_ci());
    }

    // 4. Ended standing merge request that needs attention on this card.
    if let Some(intent) = task.merge_intent.as_ref()
        && matches!(
            intent.status.as_str(),
            MERGE_INTENT_NEEDS_REVIEW | MERGE_INTENT_LAPSED | MERGE_INTENT_INVALIDATED
        )
    {
        if intent.reason.as_deref() == Some(MERGE_INTENT_REASON_REMOVED_FROM_MERGE_QUEUE) {
            let detail = intent
                .detail
                .clone()
                .unwrap_or_else(|| "Removed from the merge queue".to_owned());
            return Some(MergeBlockingState {
                kind: "queue_rejected".to_owned(),
                badge_label: "Queue rejected".to_owned(),
                status_line: detail.clone(),
                tooltip: detail,
            });
        }
        let detail = intent
            .detail
            .clone()
            .unwrap_or_else(|| "Merge request needs attention".to_owned());
        return Some(MergeBlockingState {
            kind: "merge_blocked".to_owned(),
            badge_label: "Merge blocked".to_owned(),
            status_line: detail.clone(),
            tooltip: detail,
        });
    }

    // 5. GitHub PR merge conflict (unless deferred with no merge requested).
    let merge_requested = task.merge_intent.as_ref().is_some_and(|i| i.is_active()) || has_active_trunk_intent;
    if (is_pr_conflicting && (!task.conflict_resolution_deferred || merge_requested)) || is_conflict_blocked {
        return Some(MergeBlockingState {
            kind: "conflict".to_owned(),
            badge_label: "Conflict".to_owned(),
            status_line: "Pull request has merge conflicts".to_owned(),
            tooltip: "This pull request has merge conflicts with its base branch.".to_owned(),
        });
    }

    None
}

fn queue_rejected_conflict() -> MergeBlockingState {
    MergeBlockingState {
        kind: "queue_rejected_conflict".to_owned(),
        badge_label: "Queue rejected: conflict".to_owned(),
        status_line: "Merge queue rejected due to a merge conflict".to_owned(),
        tooltip: "The merge queue rejected this pull request because of a merge conflict.".to_owned(),
    }
}

fn queue_rejected_ci() -> MergeBlockingState {
    MergeBlockingState {
        kind: "queue_rejected_ci".to_owned(),
        badge_label: "Queue rejected: CI".to_owned(),
        status_line: "Merge queue rejected due to failing checks".to_owned(),
        tooltip: "The merge queue evicted this pull request because required checks failed.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TrunkMergeIntentInsertInput;
    use crate::WorkDb;
    use crate::test_support::{create_test_chore_manual, create_test_product_named};
    use boss_protocol::{ReviewSection, TaskStatus, WorkItemPatch};
    use std::path::PathBuf;

    fn test_db() -> WorkDb {
        WorkDb::open(PathBuf::from(":memory:")).unwrap()
    }

    fn get_chore(db: &WorkDb, product_id: &str, chore_id: &str) -> Task {
        db.get_work_tree(product_id)
            .unwrap()
            .chores
            .into_iter()
            .find(|c| c.id == chore_id)
            .unwrap()
    }

    const PR: &str = "https://github.com/brianduff/flunge/pull/2143";

    fn set_pr_fields(db: &WorkDb, id: &str, ci_state: &str, mergeable_state: &str) {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET ci_required_state = ?2, pr_mergeable_state = ?3 WHERE id = ?1",
            rusqlite::params![id, ci_state, mergeable_state],
        )
        .unwrap();
    }

    fn seed_review_chore(db: &WorkDb, name: &str) -> (String, String) {
        let product = create_test_product_named(db, &format!("Prod-{name}"));
        let chore = create_test_chore_manual(db, product.id.clone(), name);
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(PR.into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        set_pr_fields(db, &chore.id, "success", "mergeable");
        (product.id, chore.id)
    }

    fn trunk_input(work_item_id: &str) -> TrunkMergeIntentInsertInput {
        TrunkMergeIntentInsertInput::builder()
            .work_item_id(work_item_id)
            .pr_url(PR)
            .pr_number(2143)
            .repo("brianduff/flunge")
            .target_branch("main")
            .build()
    }

    #[test]
    fn trunk_superseded_by_conflict_surfaces_on_card_and_blocks_ready_section() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "trunk-conflict");
        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUPERSEDED_BY_CONFLICT)
            .unwrap();

        let tree = db.get_work_tree(&product_id).unwrap();
        let card = tree.chores.iter().find(|c| c.id == chore_id).unwrap();
        let blocking = card
            .merge_blocking_state
            .as_ref()
            .expect("Trunk conflict rejection must surface on the card");
        assert_eq!(blocking.kind, "queue_rejected_conflict");
        assert_eq!(blocking.badge_label, "Queue rejected: conflict");
        assert!(!blocking.status_line.contains("boss:"));
        assert!(!card.ready_for_review, "rejected PR must not be ready_for_review");
        assert_eq!(card.review_section, Some(ReviewSection::Blocked));

        // Clearing when resubmitted and back in queue clears the badge.
        db.record_trunk_merge_intent_state(&intent.id, "pending").unwrap();
        let tree_after = db.get_work_tree(&product_id).unwrap();
        let card_after = tree_after.chores.iter().find(|c| c.id == chore_id).unwrap();
        assert_eq!(card_after.merge_blocking_state, None);
    }

    #[test]
    fn trunk_failed_eviction_surfaces_queue_rejected_ci_and_clears_on_merge() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "trunk-ci");
        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.record_trunk_merge_intent_state(&intent.id, "failed").unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "queue_rejected_ci");
        assert_eq!(blocking.badge_label, "Queue rejected: CI");

        // Merging clears the blocking state.
        db.update_work_item(
            &chore_id,
            WorkItemPatch {
                status: Some("done".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let done_card = get_chore(&db, &product_id, &chore_id);
        assert_eq!(done_card.status, TaskStatus::Done);
        assert_eq!(done_card.merge_blocking_state, None);
    }

    #[test]
    fn trunk_submit_failed_base_mismatch_and_exhausted_surface_queue_rejected() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "trunk-other");
        let intent = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();

        db.record_trunk_merge_intent_state(&intent.id, TRUNK_INTENT_SUBMIT_FAILED)
            .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");
        assert_eq!(
            item.merge_blocking_state.as_ref().unwrap().badge_label,
            "Queue rejected"
        );

        db.retire_trunk_merge_intent(&intent.id, "base_branch_mismatch")
            .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");

        let intent2 = db.insert_trunk_merge_intent(trunk_input(&chore_id)).unwrap().unwrap();
        db.retire_trunk_merge_intent(&intent2.id, "exhausted").unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        assert_eq!(item.merge_blocking_state.as_ref().unwrap().kind, "queue_rejected");
    }

    #[test]
    fn github_conflict_and_active_resolution_precedence() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-conflict");
        set_pr_fields(&db, &chore_id, "success", "conflicting");

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "conflict");
        assert_eq!(blocking.badge_label, "Conflict");

        // When a conflict resolution attempt is running, show Resolving conflict instead.
        let conn = db.connect().unwrap();
        conn.execute(
            "INSERT INTO conflict_resolutions
                 (id, work_item_id, product_id, pr_url, pr_number, head_branch, base_branch, status, created_at)
             VALUES ('crz_1', ?1, ?2, ?3, 2143, 'feat', 'main', 'running', '100')",
            rusqlite::params![chore_id, product_id, PR],
        )
        .unwrap();
        drop(conn);

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "resolving_conflict");
        assert_eq!(blocking.badge_label, "Resolving conflict");
    }

    #[test]
    fn github_merge_queue_ci_eviction_and_ended_intent_surface() {
        let db = test_db();
        let (product_id, chore_id) = seed_review_chore(&db, "gh-mq");
        let intent = db.record_merge_intent(&chore_id, PR, Some("aaaaaaa")).unwrap();
        db.note_merge_intent_left_queue(&chore_id, PR, "failed_checks", i64::MAX / 2)
            .unwrap();

        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "queue_rejected_ci");
        assert_eq!(blocking.badge_label, "Queue rejected: CI");

        db.end_merge_intent(
            &intent.id,
            &crate::MergeIntentEnd {
                status: MERGE_INTENT_NEEDS_REVIEW,
                reason: boss_protocol::MERGE_INTENT_REASON_NO_DECISION,
                detail: Some("Review the change, then merge again.".to_owned()),
                decided_head_sha: Some("bbbbbbb".to_owned()),
            },
        )
        .unwrap();
        let item = get_chore(&db, &product_id, &chore_id);
        let blocking = item.merge_blocking_state.as_ref().unwrap();
        assert_eq!(blocking.kind, "merge_blocked");
        assert_eq!(blocking.badge_label, "Merge blocked");
        assert_eq!(blocking.status_line, "Review the change, then merge again.");
    }
}
