//! Engine-derived unmet prerequisite summaries and revision block states for
//! kanban card status popovers.
//!
//! Reads the live `gating_prereqs_for` graph and each prerequisite's projected
//! state so the app renders engine-authored descriptions, links, and
//! human-action indicators without reconstructing dependency or PR logic.

use std::collections::{HashMap, HashSet};

use boss_protocol::{BlockedPrerequisite, RevisionBlockState, Task, TaskKind, TaskStatus};
use rusqlite::{Connection, OptionalExtension, params};

use crate::board_patch::BOARD_TASK_COLUMNS;
use crate::mappers::map_task_with_external_ref_parent_source_and_provenance;

/// Actionable `blocked_reason` values on a revision or prerequisite that
/// require human intervention to unblock.
const ACTIONABLE_BLOCK_REASONS: &[&str] = &[
    "human",
    "review_feedback",
    "merge_conflict",
    "ci_failure_exhausted",
    "deletion_signoff",
    "awaiting_operator_answer",
    "worker_failed",
    "spawning_attempt_retired_unsuccessfully",
];

#[derive(Clone, bon::Builder)]
#[builder(on(String, into))]
struct PrereqSnapshot {
    id: String,
    product_id: String,
    kind: TaskKind,
    name: String,
    status: TaskStatus,
    pr_url: Option<String>,
    revision_seq: Option<i64>,
    autostart: bool,
    blocked_reason: Option<String>,
    parked_at: Option<String>,
    ready_for_review: bool,
    has_in_progress_revision: bool,
    in_revision_blocked_only: bool,
    merge_queue_state: Option<String>,
    merge_blocking_progress: bool,
    pr_mergeable_state: Option<String>,
    review_required_state: Option<String>,
    ci_required_state: Option<String>,
}

impl From<&Task> for PrereqSnapshot {
    fn from(task: &Task) -> Self {
        Self {
            id: task.id.clone(),
            product_id: task.product_id.clone(),
            kind: task.kind.clone(),
            name: task.name.clone(),
            status: task.status.clone(),
            pr_url: task.pr_url.clone(),
            revision_seq: task.revision_seq,
            autostart: task.autostart,
            blocked_reason: task.blocked_reason.clone(),
            parked_at: task.parked_at.clone(),
            ready_for_review: task.ready_for_review,
            has_in_progress_revision: task.has_in_progress_revision,
            in_revision_blocked_only: task.in_revision_blocked_only,
            merge_queue_state: task.merge_queue_state.clone(),
            merge_blocking_progress: task
                .merge_blocking_state
                .as_ref()
                .is_some_and(|m| m.blocks_review_progress()),
            pr_mergeable_state: task.pr_mergeable_state.clone(),
            review_required_state: task.review_required_state.clone(),
            ci_required_state: task.ci_required_state.clone(),
        }
    }
}

/// Attach `blocked_prerequisites` to every blocked or dependency-gated card,
/// and `revision_block_state` to every chain root whose in-progress revisions
/// are all blocked.
pub(crate) fn attach(conn: &Connection, tasks: &mut [Task], chores: &mut [Task], caller: &str) {
    let mut snapshots: HashMap<String, Option<PrereqSnapshot>> = HashMap::with_capacity(tasks.len() + chores.len());
    for item in tasks.iter().chain(chores.iter()) {
        snapshots.insert(item.id.clone(), Some(PrereqSnapshot::from(item)));
    }

    for item in tasks.iter_mut().chain(chores.iter_mut()) {
        if item.status != TaskStatus::Blocked && item.blocked_reason.as_deref() != Some("dependency") {
            continue;
        }
        let prereq_ids = match crate::work_dependencies::gating_prereqs_for(conn, &item.id) {
            Ok(ids) => ids,
            Err(err) => {
                tracing::warn!(?err, task_id = %item.id, "{caller}: failed to load gating prereqs; ignoring");
                continue;
            }
        };
        let mut formatted = Vec::with_capacity(prereq_ids.len());
        for prereq_id in prereq_ids {
            if !snapshots.contains_key(&prereq_id) {
                let loaded = match load_prereq_snapshot(conn, &prereq_id) {
                    Ok(snap) => snap,
                    Err(err) => {
                        tracing::warn!(?err, prereq_id = %prereq_id, "{caller}: failed to load prereq snapshot; using fallback");
                        None
                    }
                };
                snapshots.insert(prereq_id.clone(), loaded);
            }
            let snap = snapshots.get(&prereq_id).and_then(|s| s.as_ref());
            formatted.push(format_prerequisite(&prereq_id, &item.product_id, snap));
        }
        item.blocked_prerequisites = formatted;
    }

    attach_revision_block_states(tasks, chores);
}

fn load_prereq_snapshot(conn: &Connection, prereq_id: &str) -> rusqlite::Result<Option<PrereqSnapshot>> {
    let sql = format!("SELECT {BOARD_TASK_COLUMNS} FROM tasks WHERE id = ?1 AND deleted_at IS NULL");
    let task = conn
        .query_row(
            &sql,
            params![prereq_id],
            map_task_with_external_ref_parent_source_and_provenance,
        )
        .optional()?;
    let Some(mut task) = task else {
        return Ok(None);
    };
    if let Err(err) = crate::revision_helpers::project_prereq_task(conn, &mut task) {
        tracing::warn!(?err, prereq_id = %prereq_id, "load_prereq_snapshot: failed to attach derived projections");
    }
    Ok(Some(PrereqSnapshot::from(&task)))
}

fn parse_pr_number(url: &str) -> Option<u64> {
    let without_query = url.split(['?', '#']).next()?.trim_end_matches('/');
    let mut parts = without_query.rsplit('/');
    let num = parts.next()?.parse::<u64>().ok()?;
    (parts.next() == Some("pull")).then_some(num)
}

fn human_label_for_blocked_reason(reason: &str) -> &'static str {
    match reason {
        "human" => "needs your attention",
        "review_feedback" => "needs review changes addressed",
        "merge_conflict" => "has merge conflicts",
        "ci_failure_exhausted" => "CI repair exhausted",
        "deletion_signoff" => "needs deletion sign-off",
        "awaiting_operator_answer" => "awaiting your answer",
        "worker_failed" | "spawning_attempt_retired_unsuccessfully" => "worker failed",
        "dependency" => "waiting on dependencies",
        _ => "blocked",
    }
}

fn is_actionable_block_reason(reason: &str) -> bool {
    ACTIONABLE_BLOCK_REASONS.contains(&reason)
}

fn format_prerequisite(
    prereq_id: &str,
    dependent_product_id: &str,
    snap: Option<&PrereqSnapshot>,
) -> BlockedPrerequisite {
    let Some(p) = snap else {
        return BlockedPrerequisite {
            work_item_id: prereq_id.to_owned(),
            product_id: dependent_product_id.to_owned(),
            pr_url: None,
            summary: format!("Waiting for {prereq_id} (missing work item)"),
            human_action_label: Some("missing".to_owned()),
            needs_human_action: true,
        };
    };

    if p.kind == TaskKind::Revision {
        let rev_label = match p.revision_seq {
            Some(seq) => format!("R{seq} ({})", p.name),
            None => p.name.clone(),
        };
        let summary = format!("Waiting for revision {rev_label} to finish");
        let (needs_human_action, human_action_label) = match p.status {
            TaskStatus::Blocked => match p.blocked_reason.as_deref() {
                Some(reason) => (
                    is_actionable_block_reason(reason),
                    Some(human_label_for_blocked_reason(reason).to_owned()),
                ),
                None => (false, Some("blocked".to_owned())),
            },
            TaskStatus::Todo if p.parked_at.is_some() => (true, Some("parked".to_owned())),
            TaskStatus::Todo if !p.autostart => (true, Some("needs manual start".to_owned())),
            _ => (false, None),
        };
        return BlockedPrerequisite {
            work_item_id: p.id.clone(),
            product_id: p.product_id.clone(),
            pr_url: p.pr_url.clone(),
            summary,
            human_action_label,
            needs_human_action,
        };
    }

    if p.status == TaskStatus::InReview
        && let Some(pr_url) = p.pr_url.as_deref()
    {
        let pr_ref = match parse_pr_number(pr_url) {
            Some(num) => format!("PR #{num}"),
            None => "PR".to_owned(),
        };
        let summary = format!("Waiting for {pr_ref} to merge: {}", p.name);
        let (needs_human_action, human_action_label) = if p.ready_for_review {
            (true, Some("needs your merge".to_owned()))
        } else if matches!(p.merge_queue_state.as_deref(), Some("queued" | "auto_merge_enabled")) {
            (false, Some("in merge queue".to_owned()))
        } else if p.has_in_progress_revision {
            if p.in_revision_blocked_only {
                (true, Some("revision blocked".to_owned()))
            } else {
                (false, Some("revision in progress".to_owned()))
            }
        } else if p.merge_blocking_progress || p.pr_mergeable_state.as_deref() == Some("conflicting") {
            (true, Some("needs your attention".to_owned()))
        } else if p.review_required_state.as_deref() == Some("changes_requested") {
            (true, Some("changes requested".to_owned()))
        } else if p.ci_required_state.as_deref() == Some("fail") {
            (true, Some("CI failing".to_owned()))
        } else if p.ci_required_state.as_deref() == Some("in_progress") {
            (false, Some("CI running".to_owned()))
        } else {
            (false, None)
        };
        return BlockedPrerequisite {
            work_item_id: p.id.clone(),
            product_id: p.product_id.clone(),
            pr_url: Some(pr_url.to_owned()),
            summary,
            human_action_label,
            needs_human_action,
        };
    }

    let summary = format!("Waiting for {} to finish", p.name);
    let (needs_human_action, human_action_label) = match p.status {
        TaskStatus::Blocked => match p.blocked_reason.as_deref() {
            Some(reason) => (
                is_actionable_block_reason(reason),
                Some(human_label_for_blocked_reason(reason).to_owned()),
            ),
            None => (false, Some("blocked".to_owned())),
        },
        TaskStatus::Todo if p.parked_at.is_some() => (true, Some("parked".to_owned())),
        TaskStatus::Todo if !p.autostart => (true, Some("needs manual start".to_owned())),
        TaskStatus::Active => (false, Some("in progress".to_owned())),
        _ => (false, None),
    };

    BlockedPrerequisite {
        work_item_id: p.id.clone(),
        product_id: p.product_id.clone(),
        pr_url: p.pr_url.clone(),
        summary,
        human_action_label,
        needs_human_action,
    }
}

fn attach_revision_block_states(tasks: &mut [Task], chores: &mut [Task]) {
    let mut lookup: HashMap<String, (TaskKind, Option<String>)> = HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
        lookup.insert(t.id.clone(), (t.kind.clone(), t.parent_task_id.clone()));
    }

    fn walk_to_root(start: &str, lookup: &HashMap<String, (TaskKind, Option<String>)>) -> Option<String> {
        let mut cur = start.to_owned();
        for _ in 0..20 {
            let (kind, parent_id) = lookup.get(&cur)?;
            if *kind != TaskKind::Revision {
                return Some(cur);
            }
            cur = parent_id.clone()?;
        }
        None
    }

    let mut blocked_by_root: HashMap<String, Vec<&Task>> = HashMap::new();
    for t in tasks.iter() {
        if t.kind == TaskKind::Revision
            && t.status == TaskStatus::Blocked
            && let Some(root_id) = walk_to_root(&t.id, &lookup)
        {
            blocked_by_root.entry(root_id).or_default().push(t);
        }
    }

    if blocked_by_root.is_empty() {
        return;
    }

    let mut built_states: HashMap<String, RevisionBlockState> = HashMap::new();
    for (root_id, mut revisions) in blocked_by_root {
        revisions.sort_by_key(|r| r.revision_seq.unwrap_or(i64::MAX));

        let mut seen_prereq_ids: HashSet<String> = HashSet::new();
        let mut prerequisites: Vec<BlockedPrerequisite> = Vec::new();
        let mut details: Vec<String> = Vec::new();
        let mut needs_human_action = false;
        let mut has_dependency_reason = false;

        for rev in revisions {
            for prereq in &rev.blocked_prerequisites {
                if seen_prereq_ids.insert(prereq.work_item_id.clone()) {
                    needs_human_action |= prereq.needs_human_action;
                    prerequisites.push(prereq.clone());
                }
            }
            match rev.blocked_reason.as_deref() {
                Some("dependency") => {
                    has_dependency_reason = true;
                }
                Some(reason) => {
                    if is_actionable_block_reason(reason) {
                        needs_human_action = true;
                    }
                    let detail = rev
                        .blocked_detail
                        .as_deref()
                        .filter(|d| !d.is_empty())
                        .unwrap_or(reason)
                        .to_owned();
                    if !details.contains(&detail) {
                        details.push(detail);
                    }
                }
                None => {}
            }
        }

        let summary = if needs_human_action {
            "Revision: needs attention".to_owned()
        } else if !prerequisites.is_empty() || has_dependency_reason {
            "Revision: waiting for dependencies".to_owned()
        } else if !details.is_empty() {
            "Revision: blocked".to_owned()
        } else {
            "Revision: blocked; reason not reported as requiring human action".to_owned()
        };

        built_states.insert(
            root_id,
            RevisionBlockState {
                summary,
                needs_human_action,
                details,
                prerequisites,
            },
        );
    }

    for item in tasks.iter_mut().chain(chores.iter_mut()) {
        if item.has_in_progress_revision
            && item.in_revision_blocked_only
            && let Some(state) = built_states.remove(&item.id)
        {
            item.revision_block_state = Some(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use boss_protocol::{AddDependencyInput, CreateRevisionInput, WorkItem, WorkItemPatch};

    use crate::WorkDb;
    use crate::pr_state::{FakePrStateChecker, PrOpenState};
    use crate::test_support::{create_test_chore, create_test_product};

    #[test]
    fn revision_blocked_on_open_pr_and_prior_revision_exposes_both_with_human_action() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked-prereq-rev.db");
        let db = WorkDb::open(path.clone()).unwrap();
        let product = create_test_product(&db);
        let checker = FakePrStateChecker::always(PrOpenState::Open);

        // Chain root chore with an open PR.
        let root = create_test_chore(&db, product.id.clone(), "Post-merge findings follow-up");
        db.update_work_item(
            &root.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/4100".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        // Prerequisite 1: another chore whose PR (#4255) is open and ready to merge.
        let other_chore = create_test_chore(&db, product.id.clone(), "Fix lint");
        db.update_work_item(
            &other_chore.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/4255".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
                rusqlite::params![&other_chore.id],
            )
            .unwrap();
        }

        // Revisions R1 (done), R2 (in_review with live writer), R3 (blocked on both PR #4255 and R2).
        let r1 = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root.id)
                    .name("First pass")
                    .description("r1")
                    .build(),
                &checker,
            )
            .unwrap();
        db.update_work_item(
            &r1.id,
            WorkItemPatch {
                status: Some("done".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let r2 = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root.id)
                    .name("Address review")
                    .description("r2")
                    .build(),
                &checker,
            )
            .unwrap();
        db.update_work_item(
            &r2.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();
        // Make R2 a live writer so it still gates R3 (same-chain in_review revision with active execution).
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                 VALUES ('exec_r2', ?1, 'revision_implementation', 'running', 'https://github.com/spinyfin/mono', '2026-01-01T00:00:00Z')",
                rusqlite::params![&r2.id],
            )
            .unwrap();
        }

        let r3 = db
            .create_revision(
                CreateRevisionInput::builder()
                    .parent_task_id(&root.id)
                    .name("Follow-up fix")
                    .description("r3")
                    .build(),
                &checker,
            )
            .unwrap();

        db.add_dependency(AddDependencyInput {
            dependent: r3.id.clone(),
            prerequisite: other_chore.id.clone(),
            relation: None,
        })
        .unwrap();
        db.add_dependency(AddDependencyInput {
            dependent: r3.id.clone(),
            prerequisite: r2.id.clone(),
            relation: None,
        })
        .unwrap();

        db.update_work_item(
            &r3.id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                blocked_reason: Some("dependency".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let projected_root = tree
            .chores
            .iter()
            .find(|c| c.id == root.id)
            .expect("root chore in tree");
        assert!(projected_root.has_in_progress_revision);
        assert!(projected_root.in_revision_blocked_only);

        let rev_block = projected_root
            .revision_block_state
            .as_ref()
            .expect("revision_block_state should be populated");
        assert_eq!(rev_block.summary, "Revision: needs attention");
        assert!(rev_block.needs_human_action);
        assert_eq!(rev_block.prerequisites.len(), 2);

        let pr_prereq = rev_block
            .prerequisites
            .iter()
            .find(|p| p.work_item_id == other_chore.id)
            .expect("PR #4255 prerequisite present");
        assert_eq!(pr_prereq.summary, "Waiting for PR #4255 to merge: Fix lint");
        assert_eq!(
            pr_prereq.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/4255")
        );
        assert_eq!(pr_prereq.human_action_label.as_deref(), Some("needs your merge"));
        assert!(pr_prereq.needs_human_action);

        let r2_prereq = rev_block
            .prerequisites
            .iter()
            .find(|p| p.work_item_id == r2.id)
            .expect("R2 prerequisite present");
        assert_eq!(r2_prereq.summary, "Waiting for revision R2 (Address review) to finish");
        assert!(!r2_prereq.needs_human_action);

        // Single-item read (`get_work_item`) and runtime patch (`get_work_runtime_patch`) must agree.
        let WorkItem::Chore(single_root) = db.get_work_item(&root.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(single_root.revision_block_state, projected_root.revision_block_state);

        let patch = db
            .get_work_runtime_patch(&product.id, std::slice::from_ref(&root.id))
            .unwrap();
        let patched_root = patch
            .items
            .iter()
            .find_map(|entry| match &entry.item {
                WorkItem::Chore(t) | WorkItem::Task(t) if t.id == root.id => Some(t),
                _ => None,
            })
            .expect("root in runtime patch");
        assert_eq!(patched_root.revision_block_state, projected_root.revision_block_state);
    }
}
