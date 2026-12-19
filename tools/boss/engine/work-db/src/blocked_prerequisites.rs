//! Engine-derived unmet prerequisite summaries and block states for kanban
//! card status popovers.
//!
//! Reads the live `gating_prereqs_for` graph and each prerequisite's projected
//! state so the app renders engine-authored descriptions, links, and
//! human-action indicators without reconstructing dependency or PR logic.

use std::collections::{HashMap, HashSet};

use boss_protocol::{BlockedPrerequisite, Task, TaskKind, TaskStatus, WorkItemBlockState};
use rusqlite::{Connection, OptionalExtension, params};

use crate::board_patch::BOARD_TASK_COLUMNS;
use crate::mappers::map_task_with_external_ref_parent_source_and_provenance;
use crate::status_reason::{PrStateInputs, classify_blocked_reason_code, classify_pr_state, walk_to_root};

#[derive(Clone)]
enum PrereqSnapshot {
    Task(Box<Task>),
    Project(ProjectPrereqSnapshot),
}

#[derive(Clone)]
struct ProjectPrereqSnapshot {
    id: String,
    product_id: String,
    name: String,
    status: String,
    parked_at: Option<String>,
}

/// Attach `blocked_prerequisites` to every dependency-gated card,
/// `block_state` to every blocked card itself, and `revision_block_state` to
/// every chain root whose in-progress revisions are all blocked.
///
/// Reuses `prefetched_gating` from `status_reason::attach` so board reads do
/// not repeat `gating_prereqs_for` queries. In-slice cards are formatted by
/// reference rather than cloned because `Task` is large and board assembly
/// runs on bounded-stack threads.
pub(crate) fn attach(
    conn: &Connection,
    tasks: &mut [Task],
    chores: &mut [Task],
    prefetched_gating: &HashMap<String, Vec<String>>,
    caller: &str,
) {
    struct Pending {
        id: String,
        product_id: String,
        prereq_ids: Vec<String>,
    }

    let in_slice: HashSet<String> = tasks.iter().chain(chores.iter()).map(|item| item.id.clone()).collect();
    let mut pending = Vec::new();
    for item in tasks.iter().chain(chores.iter()) {
        let prereq_ids = if let Some(cached) = prefetched_gating.get(&item.id) {
            cached.clone()
        } else if item.blocked_reason.as_deref() == Some("dependency") {
            match crate::work_dependencies::gating_prereqs_for(conn, &item.id) {
                Ok(ids) => ids,
                Err(err) => {
                    tracing::warn!(?err, task_id = %item.id, "{caller}: failed to load gating prereqs; ignoring");
                    continue;
                }
            }
        } else {
            continue;
        };
        pending.push(Pending {
            id: item.id.clone(),
            product_id: item.product_id.clone(),
            prereq_ids,
        });
    }

    let mut extra: HashMap<String, Option<PrereqSnapshot>> = HashMap::new();
    for item in &pending {
        for prereq_id in &item.prereq_ids {
            if in_slice.contains(prereq_id) || extra.contains_key(prereq_id) {
                continue;
            }
            let loaded = match load_prereq_snapshot(conn, prereq_id) {
                Ok(snap) => snap,
                Err(err) => {
                    tracing::warn!(
                        ?err,
                        prereq_id = %prereq_id,
                        "{caller}: failed to load prereq snapshot; using fallback"
                    );
                    None
                }
            };
            extra.insert(prereq_id.clone(), loaded);
        }
    }

    let mut formatted_by_id: HashMap<String, Vec<BlockedPrerequisite>> = HashMap::with_capacity(pending.len());
    for item in &pending {
        let mut formatted = Vec::with_capacity(item.prereq_ids.len());
        for prereq_id in &item.prereq_ids {
            if let Some(task) = tasks.iter().chain(chores.iter()).find(|task| task.id == *prereq_id) {
                formatted.push(format_task_prerequisite(task));
            } else {
                let snap = extra.get(prereq_id).and_then(|snap| snap.as_ref());
                formatted.push(format_prerequisite(prereq_id, &item.product_id, snap));
            }
        }
        formatted_by_id.insert(item.id.clone(), formatted);
    }

    for item in tasks.iter_mut().chain(chores.iter_mut()) {
        if let Some(formatted) = formatted_by_id.remove(&item.id) {
            item.blocked_prerequisites = formatted;
        }
    }

    attach_item_block_states(tasks, chores);
    attach_revision_block_states(tasks, chores);
}

fn load_prereq_snapshot(conn: &Connection, prereq_id: &str) -> rusqlite::Result<Option<PrereqSnapshot>> {
    if prereq_id.starts_with("proj_") {
        let project = conn
            .query_row(
                "SELECT id, product_id, name, status, parked_at FROM projects WHERE id = ?1",
                params![prereq_id],
                |row| {
                    Ok(ProjectPrereqSnapshot {
                        id: row.get(0)?,
                        product_id: row.get(1)?,
                        name: row.get(2)?,
                        status: row.get(3)?,
                        parked_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        return Ok(project.map(PrereqSnapshot::Project));
    }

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
    Ok(Some(PrereqSnapshot::Task(Box::new(task))))
}

fn blocked_prereq_action(blocked_reason: Option<&str>) -> (bool, Option<String>) {
    match blocked_reason.map(str::trim).filter(|s| !s.is_empty()) {
        Some(reason) => {
            let (tone, label, _is_unknown) = classify_blocked_reason_code(reason);
            (tone == "attention", Some(label))
        }
        None => (false, Some("reason unknown".to_owned())),
    }
}

fn pr_ref_label(pr_url: &str) -> String {
    if let Some(label) = boss_github::pr_url::repo_pr_label(pr_url) {
        return label;
    }
    match boss_github::pr_url::pr_number_from_url(pr_url) {
        Some(num) => format!("PR #{num}"),
        None => "PR".to_owned(),
    }
}

fn format_prerequisite(
    prereq_id: &str,
    dependent_product_id: &str,
    snap: Option<&PrereqSnapshot>,
) -> BlockedPrerequisite {
    let Some(snap) = snap else {
        return BlockedPrerequisite {
            work_item_id: prereq_id.to_owned(),
            product_id: dependent_product_id.to_owned(),
            pr_url: None,
            summary: format!("Waiting for {prereq_id} (missing work item)"),
            human_action_label: Some("missing".to_owned()),
            needs_human_action: true,
        };
    };

    match snap {
        PrereqSnapshot::Project(proj) => format_project_prerequisite(proj),
        PrereqSnapshot::Task(p) => format_task_prerequisite(p),
    }
}

fn format_project_prerequisite(proj: &ProjectPrereqSnapshot) -> BlockedPrerequisite {
    let summary = format!("Waiting for project {} to finish", proj.name);
    let (needs_human_action, human_action_label) = if proj.parked_at.is_some() {
        (true, Some("parked".to_owned()))
    } else {
        match proj.status.as_str() {
            "blocked" => (false, Some("blocked".to_owned())),
            "active" => (false, Some("in progress".to_owned())),
            _ => (false, None),
        }
    };
    BlockedPrerequisite {
        work_item_id: proj.id.clone(),
        product_id: proj.product_id.clone(),
        pr_url: None,
        summary,
        human_action_label,
        needs_human_action,
    }
}

fn format_task_prerequisite(p: &Task) -> BlockedPrerequisite {
    if p.kind == TaskKind::Revision {
        let rev_label = match p.revision_seq {
            Some(seq) => format!("R{seq} ({})", p.name),
            None => p.name.clone(),
        };
        let summary = format!("Waiting for revision {rev_label} to finish");
        let (needs_human_action, human_action_label) = match p.status {
            TaskStatus::Blocked => blocked_prereq_action(p.blocked_reason.as_deref()),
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
        let pr_ref = pr_ref_label(pr_url);
        let summary = format!("Waiting for {pr_ref} to merge: {}", p.name);
        let (tone, human_action_label) = classify_pr_state(
            &PrStateInputs::builder()
                .maybe_merge_queue_state(p.merge_queue_state.as_deref())
                .maybe_merge_queue_detail(p.merge_queue_detail.as_deref())
                .maybe_pr_mergeable_state(p.pr_mergeable_state.as_deref())
                .maybe_ci_required_state(p.ci_required_state.as_deref())
                .maybe_review_required_state(p.review_required_state.as_deref())
                .has_in_progress_revision(p.has_in_progress_revision)
                .in_revision_blocked_only(p.in_revision_blocked_only)
                .merge_blocking_blocks_review(
                    p.merge_blocking_state
                        .as_ref()
                        .is_some_and(|m| m.blocks_review_progress()),
                )
                .ai_reviewing(p.ai_reviewing)
                .maybe_ai_review_state(p.ai_review_state.as_deref())
                .ready_for_review(p.ready_for_review)
                .build(),
        );
        return BlockedPrerequisite {
            work_item_id: p.id.clone(),
            product_id: p.product_id.clone(),
            pr_url: Some(pr_url.to_owned()),
            summary,
            human_action_label,
            needs_human_action: tone == "attention",
        };
    }

    let summary = format!("Waiting for {} to finish", p.name);
    let (needs_human_action, human_action_label) = match p.status {
        TaskStatus::Blocked => blocked_prereq_action(p.blocked_reason.as_deref()),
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

fn build_block_state<'a>(is_revision: bool, items: impl IntoIterator<Item = &'a Task>) -> WorkItemBlockState {
    let mut seen_prereq_ids: HashSet<String> = HashSet::new();
    let mut prerequisites: Vec<BlockedPrerequisite> = Vec::new();
    let mut details: Vec<String> = Vec::new();
    let mut needs_human_action = false;
    let mut has_dependency_reason = false;
    let mut has_unknown_reason = false;

    for item in items {
        for prereq in &item.blocked_prerequisites {
            if seen_prereq_ids.insert(prereq.work_item_id.clone()) {
                needs_human_action |= prereq.needs_human_action;
                prerequisites.push(prereq.clone());
            }
        }
        match item.blocked_reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some("dependency") => {
                has_dependency_reason = true;
            }
            Some(reason) => {
                let (tone, _label, is_unknown) = classify_blocked_reason_code(reason);
                if tone == "attention" {
                    needs_human_action = true;
                }
                if is_unknown {
                    has_unknown_reason = true;
                }
                let detail = item
                    .blocked_detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(str::to_owned)
                    .or_else(|| (!is_unknown).then(|| reason.to_owned()));
                if let Some(detail) = detail
                    && !details.contains(&detail)
                {
                    details.push(detail);
                }
            }
            None => {
                has_unknown_reason = true;
                if let Some(detail) = item
                    .blocked_detail
                    .as_deref()
                    .map(str::trim)
                    .filter(|d| !d.is_empty())
                    .map(str::to_owned)
                    && !details.contains(&detail)
                {
                    details.push(detail);
                }
            }
        }
    }

    let summary = if is_revision {
        if needs_human_action {
            "Revision: needs attention".to_owned()
        } else if !prerequisites.is_empty() || has_dependency_reason {
            "Revision: waiting for dependencies".to_owned()
        } else if !details.is_empty() && !has_unknown_reason {
            "Revision: blocked".to_owned()
        } else {
            "Revision: blocked — reason unknown".to_owned()
        }
    } else if needs_human_action {
        "Blocked: needs attention".to_owned()
    } else if !prerequisites.is_empty() || has_dependency_reason {
        "Blocked: waiting for dependencies".to_owned()
    } else if !details.is_empty() && !has_unknown_reason {
        "Blocked".to_owned()
    } else {
        "Blocked: reason unknown".to_owned()
    };

    WorkItemBlockState {
        summary,
        needs_human_action,
        details,
        prerequisites,
    }
}

fn attach_item_block_states(tasks: &mut [Task], chores: &mut [Task]) {
    for item in tasks.iter_mut().chain(chores.iter_mut()) {
        if item.status != TaskStatus::Blocked {
            continue;
        }
        let is_revision = item.kind == TaskKind::Revision;
        item.block_state = Some(Box::new(build_block_state(is_revision, std::iter::once(&*item))));
    }
}

fn attach_revision_block_states(tasks: &mut [Task], chores: &mut [Task]) {
    let mut lookup: HashMap<String, (TaskKind, Option<String>)> = HashMap::new();
    for t in tasks.iter().chain(chores.iter()) {
        lookup.insert(t.id.clone(), (t.kind.clone(), t.parent_task_id.clone()));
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

    let mut built_states: HashMap<String, Box<WorkItemBlockState>> = HashMap::new();
    for (root_id, mut revisions) in blocked_by_root {
        revisions.sort_by_key(|r| r.revision_seq.unwrap_or(i64::MAX));
        built_states.insert(root_id, Box::new(build_block_state(true, revisions)));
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
    use boss_protocol::{
        AddDependencyInput, BLOCKED_REASON_AWAITING_GATEKEEPER, CreateProjectInput, CreateRevisionInput, WorkItem,
        WorkItemPatch,
    };

    use super::*;
    use crate::WorkDb;
    use crate::pr_state::{FakePrStateChecker, PrOpenState};
    use crate::test_support::{create_test_chore, create_test_product};
    use crate::{
        AI_REVIEW_STATE_NOT_REVIEWED, AI_REVIEW_STATE_REVIEW_QUEUED, AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS,
        AI_REVIEW_STATE_REVIEWING,
    };

    fn base_pr_snapshot() -> Task {
        Task::builder()
            .id("task_pr")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("Fix lint")
            .description("")
            .status(TaskStatus::InReview)
            .pr_url("https://github.com/spinyfin/mono/pull/4255")
            .ready_for_review(true)
            .pr_mergeable_state("mergeable")
            .ci_required_state("success")
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build()
    }

    fn base_task_snapshot(kind: TaskKind, status: TaskStatus) -> Task {
        Task::builder()
            .id("task_1")
            .product_id("prod_1")
            .kind(kind)
            .name("Background work")
            .description("")
            .status(status)
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build()
    }

    #[test]
    fn format_prerequisite_covers_pr_precedence_and_url_subpaths() {
        struct Case {
            name: &'static str,
            mutate: fn(&mut Task),
            expected_summary: &'static str,
            expected_label: Option<&'static str>,
            expected_needs_human: bool,
        }

        let cases = [
            Case {
                name: "ready PR needs merge (including /files URL subpath)",
                mutate: |p| {
                    p.pr_url = Some("https://github.com/spinyfin/mono/pull/4255/files".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("needs your merge"),
                expected_needs_human: true,
            },
            Case {
                name: "queued ready PR stays in merge queue",
                mutate: |p| {
                    p.merge_queue_state = Some("queued".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("in merge queue"),
                expected_needs_human: false,
            },
            Case {
                name: "auto_merge_enabled ready PR shows merge requested",
                mutate: |p| {
                    p.merge_queue_state = Some("auto_merge_enabled".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("merge requested"),
                expected_needs_human: false,
            },
            Case {
                name: "blocked in-progress revision",
                mutate: |p| {
                    p.ready_for_review = false;
                    p.has_in_progress_revision = true;
                    p.in_revision_blocked_only = true;
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("revision blocked"),
                expected_needs_human: true,
            },
            Case {
                name: "running in-progress revision",
                mutate: |p| {
                    p.ready_for_review = false;
                    p.has_in_progress_revision = true;
                    p.in_revision_blocked_only = false;
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("revision in progress"),
                expected_needs_human: false,
            },
            Case {
                name: "conflicting PR needs attention",
                mutate: |p| {
                    p.ready_for_review = false;
                    p.pr_mergeable_state = Some("conflicting".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("merge conflict"),
                expected_needs_human: true,
            },
            Case {
                name: "changes requested beats ready_for_review",
                mutate: |p| {
                    p.review_required_state = Some("changes_requested".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("changes requested"),
                expected_needs_human: true,
            },
            Case {
                name: "CI failing",
                mutate: |p| {
                    p.ready_for_review = false;
                    p.ci_required_state = Some("fail".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("CI failed"),
                expected_needs_human: true,
            },
            Case {
                name: "AI review running beats ready_for_review",
                mutate: |p| {
                    p.ai_reviewing = true;
                    p.ai_review_state = Some(AI_REVIEW_STATE_REVIEWING.to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("AI review in progress"),
                expected_needs_human: false,
            },
            Case {
                name: "AI review queued beats ready_for_review",
                mutate: |p| {
                    p.ai_review_state = Some(AI_REVIEW_STATE_REVIEW_QUEUED.to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("AI review in progress"),
                expected_needs_human: false,
            },
            Case {
                name: "AI review findings beats ready_for_review",
                mutate: |p| {
                    p.ai_review_state = Some(AI_REVIEW_STATE_REVIEWED_WITH_FINDINGS.to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("AI review findings"),
                expected_needs_human: false,
            },
            Case {
                name: "not_reviewed PR awaits AI review rather than human merge",
                mutate: |p| {
                    p.ai_review_state = Some(AI_REVIEW_STATE_NOT_REVIEWED.to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("awaiting AI review"),
                expected_needs_human: false,
            },
            Case {
                name: "CI running",
                mutate: |p| {
                    p.ready_for_review = false;
                    p.ci_required_state = Some("in_progress".to_owned());
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: Some("CI running"),
                expected_needs_human: false,
            },
            Case {
                name: "unpolled PR has no label",
                mutate: |p| {
                    p.ready_for_review = false;
                    p.ci_required_state = None;
                },
                expected_summary: "Waiting for mono#4255 to merge: Fix lint",
                expected_label: None,
                expected_needs_human: false,
            },
        ];

        for case in cases {
            let mut snap = base_pr_snapshot();
            (case.mutate)(&mut snap);
            let id = snap.id.clone();
            let out = format_prerequisite(&id, "prod_1", Some(&PrereqSnapshot::Task(Box::new(snap))));
            assert_eq!(out.summary, case.expected_summary, "case: {}", case.name);
            assert_eq!(
                out.human_action_label.as_deref(),
                case.expected_label,
                "case: {}",
                case.name
            );
            assert_eq!(out.needs_human_action, case.expected_needs_human, "case: {}", case.name);
        }
    }

    #[test]
    fn format_prerequisite_covers_missing_projects_revisions_and_non_pr_chores() {
        // Missing work item.
        let missing = format_prerequisite("task_missing", "prod_1", None);
        assert_eq!(missing.summary, "Waiting for task_missing (missing work item)");
        assert_eq!(missing.human_action_label.as_deref(), Some("missing"));
        assert!(missing.needs_human_action);

        // Project prerequisites: active, blocked, parked.
        let active_proj = format_prerequisite(
            "proj_1",
            "prod_1",
            Some(&PrereqSnapshot::Project(ProjectPrereqSnapshot {
                id: "proj_1".to_owned(),
                product_id: "prod_1".to_owned(),
                name: "Migration".to_owned(),
                status: "active".to_owned(),
                parked_at: None,
            })),
        );
        assert_eq!(active_proj.summary, "Waiting for project Migration to finish");
        assert_eq!(active_proj.human_action_label.as_deref(), Some("in progress"));
        assert!(!active_proj.needs_human_action);

        let parked_proj = format_prerequisite(
            "proj_2",
            "prod_1",
            Some(&PrereqSnapshot::Project(ProjectPrereqSnapshot {
                id: "proj_2".to_owned(),
                product_id: "prod_1".to_owned(),
                name: "Paused work".to_owned(),
                status: "todo".to_owned(),
                parked_at: Some("2026-01-01T00:00:00Z".to_owned()),
            })),
        );
        assert_eq!(parked_proj.summary, "Waiting for project Paused work to finish");
        assert_eq!(parked_proj.human_action_label.as_deref(), Some("parked"));
        assert!(parked_proj.needs_human_action);

        // Non-PR chores: parked, manual-start todo, blocked actionable, active.
        let mut parked_chore = base_task_snapshot(TaskKind::Chore, TaskStatus::Todo);
        parked_chore.parked_at = Some("2026-01-01T00:00:00Z".to_owned());
        let out = format_prerequisite("task_1", "prod_1", Some(&PrereqSnapshot::Task(Box::new(parked_chore))));
        assert_eq!(out.summary, "Waiting for Background work to finish");
        assert_eq!(out.human_action_label.as_deref(), Some("parked"));
        assert!(out.needs_human_action);

        let mut manual_chore = base_task_snapshot(TaskKind::Chore, TaskStatus::Todo);
        manual_chore.autostart = false;
        let out = format_prerequisite("task_1", "prod_1", Some(&PrereqSnapshot::Task(Box::new(manual_chore))));
        assert_eq!(out.human_action_label.as_deref(), Some("needs manual start"));
        assert!(out.needs_human_action);

        let mut blocked_chore = base_task_snapshot(TaskKind::Chore, TaskStatus::Blocked);
        blocked_chore.blocked_reason = Some("worker_failed".to_owned());
        let out = format_prerequisite("task_1", "prod_1", Some(&PrereqSnapshot::Task(Box::new(blocked_chore))));
        assert_eq!(out.human_action_label.as_deref(), Some("worker failed"));
        assert!(out.needs_human_action);

        let active_chore = base_task_snapshot(TaskKind::Chore, TaskStatus::Active);
        let out = format_prerequisite("task_1", "prod_1", Some(&PrereqSnapshot::Task(Box::new(active_chore))));
        assert_eq!(out.human_action_label.as_deref(), Some("in progress"));
        assert!(!out.needs_human_action);

        // Blocked revision with actionable reason vs manual-start todo revision.
        let mut blocked_rev = base_task_snapshot(TaskKind::Revision, TaskStatus::Blocked);
        blocked_rev.revision_seq = Some(2);
        blocked_rev.blocked_reason = Some("merge_conflict".to_owned());
        let out = format_prerequisite("task_1", "prod_1", Some(&PrereqSnapshot::Task(Box::new(blocked_rev))));
        assert_eq!(out.summary, "Waiting for revision R2 (Background work) to finish");
        assert_eq!(
            out.human_action_label.as_deref(),
            Some("merge conflict needs attention")
        );
        assert!(out.needs_human_action);
    }

    #[test]
    fn attach_block_states_handles_non_dependency_reasons_and_shared_prereq_dedup() {
        let shared_prereq = BlockedPrerequisite {
            work_item_id: "task_shared".to_owned(),
            product_id: "prod_1".to_owned(),
            pr_url: Some("https://github.com/spinyfin/mono/pull/99".to_owned()),
            summary: "Waiting for PR #99 to merge: Shared".to_owned(),
            human_action_label: Some("needs your merge".to_owned()),
            needs_human_action: true,
        };

        let mut root = Task::builder()
            .id("task_root")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("Root")
            .description("")
            .status(TaskStatus::InReview)
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .has_in_progress_revision(true)
            .in_revision_blocked_only(true)
            .build();

        let mut rev1 = Task::builder()
            .id("task_r1")
            .product_id("prod_1")
            .kind(TaskKind::Revision)
            .parent_task_id("task_root")
            .name("R1")
            .description("")
            .status(TaskStatus::Blocked)
            .blocked_reason("dependency")
            .revision_seq(1)
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build();
        rev1.blocked_prerequisites = vec![shared_prereq.clone()];

        let mut rev2 = Task::builder()
            .id("task_r2")
            .product_id("prod_1")
            .kind(TaskKind::Revision)
            .parent_task_id("task_root")
            .name("R2")
            .description("")
            .status(TaskStatus::Blocked)
            .blocked_reason("human")
            .blocked_detail("Needs manual decision")
            .revision_seq(2)
            .created_at("2026-01-01T00:00:01Z")
            .updated_at("2026-01-01T00:00:01Z")
            .build();
        rev2.blocked_prerequisites = vec![shared_prereq];

        let blocked_chore = Task::builder()
            .id("task_chore")
            .product_id("prod_1")
            .kind(TaskKind::Chore)
            .name("Blocked chore")
            .description("")
            .status(TaskStatus::Blocked)
            .blocked_reason("worker_failed")
            .blocked_detail("Worker exited 1")
            .created_at("2026-01-01T00:00:00Z")
            .updated_at("2026-01-01T00:00:00Z")
            .build();

        let mut tasks = vec![rev1, rev2];
        let mut chores = vec![root, blocked_chore];
        attach_item_block_states(&mut tasks, &mut chores);
        attach_revision_block_states(&mut tasks, &mut chores);

        // Standalone blocked revision gets Revision-prefixed block_state.
        let r1_state = tasks[0].block_state.as_ref().expect("r1 block_state");
        assert_eq!(r1_state.summary, "Revision: needs attention");
        assert!(r1_state.needs_human_action);
        assert_eq!(r1_state.prerequisites.len(), 1);

        // Standalone blocked chore gets Blocked-prefixed block_state.
        let chore_state = chores[1].block_state.as_ref().expect("chore block_state");
        assert_eq!(chore_state.summary, "Blocked: needs attention");
        assert!(chore_state.needs_human_action);
        assert_eq!(chore_state.details, vec!["Worker exited 1".to_owned()]);

        // Chain root merges both revisions, deduplicating the shared prerequisite.
        root = chores.remove(0);
        let rev_state = root.revision_block_state.as_ref().expect("root revision_block_state");
        assert_eq!(rev_state.summary, "Revision: needs attention");
        assert!(rev_state.needs_human_action);
        assert_eq!(rev_state.prerequisites.len(), 1);
        assert_eq!(rev_state.details, vec!["Needs manual decision".to_owned()]);
    }

    #[test]
    fn blocked_task_depending_on_unfinished_project_loads_project_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked-prereq-project.db");
        let db = WorkDb::open(path).unwrap();
        let product = create_test_product(&db);

        let project = db
            .create_project(CreateProjectInput {
                product_id: product.id.clone(),
                name: "Auth migration".to_owned(),
                description: None,
                goal: None,
                autostart: true,
                no_design_task: false,
                design_reasoning_effort_xhigh: false,
            })
            .unwrap();
        db.update_work_item(
            &project.id,
            WorkItemPatch {
                status: Some("active".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let chore = create_test_chore(&db, product.id.clone(), "Cleanup legacy auth");
        db.add_dependency(AddDependencyInput {
            dependent: chore.id.clone(),
            prerequisite: project.id.clone(),
            relation: None,
        })
        .unwrap();
        db.update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                blocked_reason: Some("dependency".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let projected = tree.chores.iter().find(|c| c.id == chore.id).expect("chore in tree");
        let block_state = projected.block_state.as_ref().expect("block_state populated");
        assert_eq!(block_state.summary, "Blocked: waiting for dependencies");
        assert!(!block_state.needs_human_action);
        assert_eq!(block_state.prerequisites.len(), 1);
        let prereq = &block_state.prerequisites[0];
        assert_eq!(prereq.work_item_id, project.id);
        assert_eq!(prereq.product_id, product.id);
        assert_eq!(prereq.summary, "Waiting for project Auth migration to finish");
        assert_eq!(prereq.human_action_label.as_deref(), Some("in progress"));
        assert!(!prereq.needs_human_action);
        assert_eq!(prereq.pr_url, None);

        let WorkItem::Chore(single) = db.get_work_item(&chore.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(single.block_state, projected.block_state);
    }

    #[test]
    fn pr_prerequisite_respects_ai_review_changes_requested_and_merge_queue_on_tree_and_single_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked-prereq-pr-states.db");
        let db = WorkDb::open(path.clone()).unwrap();
        let product = create_test_product(&db);

        let make_ready_pr_chore = |name: &str, pr_num: u64| {
            let c = create_test_chore(&db, product.id.clone(), name);
            db.update_work_item(
                &c.id,
                WorkItemPatch {
                    status: Some("in_review".to_owned()),
                    pr_url: Some(format!("https://github.com/spinyfin/mono/pull/{pr_num}")),
                    ..Default::default()
                },
            )
            .unwrap();
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable' WHERE id = ?1",
                rusqlite::params![&c.id],
            )
            .unwrap();
            c
        };

        let ai_review_pr = make_ready_pr_chore("Pending AI review", 4301);
        let changes_req_pr = make_ready_pr_chore("Requested changes", 4302);
        let queued_pr = make_ready_pr_chore("Already queued", 4303);

        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                 VALUES ('exec_review_4301', ?1, 'pr_review', 'running', 'https://github.com/spinyfin/mono', '2026-01-01T00:00:00Z')",
                rusqlite::params![&ai_review_pr.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET review_required_state = 'changes_requested' WHERE id = ?1",
                rusqlite::params![&changes_req_pr.id],
            )
            .unwrap();
            conn.execute(
                "UPDATE tasks SET merge_queue_state = 'queued' WHERE id = ?1",
                rusqlite::params![&queued_pr.id],
            )
            .unwrap();
        }

        let dependent = create_test_chore(&db, product.id.clone(), "Dependent task");
        for prereq in [&ai_review_pr, &changes_req_pr, &queued_pr] {
            db.add_dependency(AddDependencyInput {
                dependent: dependent.id.clone(),
                prerequisite: prereq.id.clone(),
                relation: None,
            })
            .unwrap();
        }
        db.update_work_item(
            &dependent.id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                blocked_reason: Some("dependency".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();
        let projected = tree
            .chores
            .iter()
            .find(|c| c.id == dependent.id)
            .expect("dependent in tree");
        let block_state = projected.block_state.as_ref().expect("block_state");

        let find = |id: &str| {
            block_state
                .prerequisites
                .iter()
                .find(|p| p.work_item_id == id)
                .expect("prereq present")
        };

        let p_ai = find(&ai_review_pr.id);
        assert_eq!(p_ai.human_action_label.as_deref(), Some("AI review in progress"));
        assert!(!p_ai.needs_human_action);

        let p_changes = find(&changes_req_pr.id);
        assert_eq!(p_changes.human_action_label.as_deref(), Some("changes requested"));
        assert!(p_changes.needs_human_action);

        let p_queued = find(&queued_pr.id);
        assert_eq!(p_queued.human_action_label.as_deref(), Some("in merge queue"));
        assert!(!p_queued.needs_human_action);

        // Single-item read (`get_work_item`) must attach AI review state before formatting too.
        let WorkItem::Chore(single) = db.get_work_item(&dependent.id).unwrap() else {
            panic!("expected chore");
        };
        assert_eq!(single.block_state, projected.block_state);
    }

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

        // Prerequisite 1: another chore whose PR (#4255) is open, reviewed clean, and ready to merge.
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
                "UPDATE tasks SET ci_required_state = 'success', pr_mergeable_state = 'mergeable', pr_head_sha = 'head4255' WHERE id = ?1",
                rusqlite::params![&other_chore.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO work_executions (id, work_item_id, kind, status, repo_remote_url, created_at)
                 VALUES ('exec_review_4255', ?1, 'pr_review', 'completed', 'https://github.com/spinyfin/mono', '2026-01-01T00:00:00Z')",
                rusqlite::params![&other_chore.id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO pr_review_verdicts (id, execution_id, work_item_id, head_sha, gate_outcome, created_at)
                 VALUES ('verdict_4255', 'exec_review_4255', ?1, 'head4255', 'completed_clean', '2026-01-01T00:00:01Z')",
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
        // R2's live writer keeps it gating R3, and counts as running work on
        // the root, so the parent is not blocked-only and does not get
        // `revision_block_state`. The two prerequisites live on R3.
        assert!(!projected_root.in_revision_blocked_only);
        assert!(projected_root.revision_block_state.is_none());

        let projected_r3 = tree.tasks.iter().find(|t| t.id == r3.id).expect("r3 in tree");
        let block_state = projected_r3
            .block_state
            .as_ref()
            .expect("blocked R3 should carry block_state");
        assert_eq!(block_state.summary, "Revision: needs attention");
        assert!(block_state.needs_human_action);
        assert_eq!(block_state.prerequisites.len(), 2);

        let pr_prereq = block_state
            .prerequisites
            .iter()
            .find(|p| p.work_item_id == other_chore.id)
            .expect("PR #4255 prerequisite present");
        assert_eq!(pr_prereq.summary, "Waiting for mono#4255 to merge: Fix lint");
        assert_eq!(
            pr_prereq.pr_url.as_deref(),
            Some("https://github.com/spinyfin/mono/pull/4255")
        );
        assert_eq!(pr_prereq.human_action_label.as_deref(), Some("needs your merge"));
        assert!(pr_prereq.needs_human_action);

        let r2_prereq = block_state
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
        let WorkItem::Task(single_r3) = db.get_work_item(&r3.id).unwrap() else {
            panic!("expected task");
        };
        assert_eq!(single_r3.block_state, projected_r3.block_state);

        let patch = db
            .get_work_runtime_patch(&product.id, &[root.id.clone(), r3.id.clone()])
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
        let patched_r3 = patch
            .items
            .iter()
            .find_map(|entry| match &entry.item {
                WorkItem::Chore(t) | WorkItem::Task(t) if t.id == r3.id => Some(t),
                _ => None,
            })
            .expect("r3 in runtime patch");
        assert_eq!(patched_r3.block_state, projected_r3.block_state);
    }

    #[test]
    fn awaiting_gatekeeper_agrees_between_status_reason_and_block_state_for_standalone_and_prereq() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked-prereq-gatekeeper.db");
        let db = WorkDb::open(path).unwrap();
        let product = create_test_product(&db);

        let gatekeeper_prereq = create_test_chore(&db, product.id.clone(), "Needs gatekeeper");
        db.update_work_item(
            &gatekeeper_prereq.id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                blocked_reason: Some(BLOCKED_REASON_AWAITING_GATEKEEPER.to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let dependent = create_test_chore(&db, product.id.clone(), "Waiting on gatekeeper item");
        db.add_dependency(AddDependencyInput {
            dependent: dependent.id.clone(),
            prerequisite: gatekeeper_prereq.id.clone(),
            relation: None,
        })
        .unwrap();
        db.update_work_item(
            &dependent.id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                blocked_reason: Some("dependency".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let unknown_item = create_test_chore(&db, product.id.clone(), "No reason recorded");
        db.update_work_item(
            &unknown_item.id,
            WorkItemPatch {
                status: Some("blocked".to_owned()),
                ..Default::default()
            },
        )
        .unwrap();

        let tree = db.get_work_tree(&product.id).unwrap();

        // Standalone item in awaiting_gatekeeper: both payloads report attention.
        let standalone = tree
            .chores
            .iter()
            .find(|c| c.id == gatekeeper_prereq.id)
            .expect("standalone chore");
        let standalone_status = standalone
            .blocked_status_summary
            .as_ref()
            .expect("blocked_status_summary");
        let standalone_block = standalone.block_state.as_ref().expect("block_state");
        assert_eq!(standalone_status.tone, "attention");
        assert!(standalone_block.needs_human_action);
        assert_eq!(standalone_block.summary, "Blocked: needs attention");

        // Dependent item whose prerequisite is in awaiting_gatekeeper: prerequisite
        // carries the shared label and raises needs_human_action.
        let dep = tree
            .chores
            .iter()
            .find(|c| c.id == dependent.id)
            .expect("dependent chore");
        let dep_block = dep.block_state.as_ref().expect("dependent block_state");
        assert!(dep_block.needs_human_action);
        assert_eq!(dep_block.summary, "Blocked: needs attention");
        let prereq_entry = dep_block
            .prerequisites
            .iter()
            .find(|p| p.work_item_id == gatekeeper_prereq.id)
            .expect("gatekeeper prerequisite");
        assert!(prereq_entry.needs_human_action);
        assert_eq!(
            prereq_entry.human_action_label.as_deref(),
            Some("awaiting gatekeeper decision")
        );

        // No-reason blocked item uses "reason unknown" wording in both payloads.
        let unk = tree
            .chores
            .iter()
            .find(|c| c.id == unknown_item.id)
            .expect("unknown chore");
        let unk_status = unk.blocked_status_summary.as_ref().expect("unk status summary");
        let unk_block = unk.block_state.as_ref().expect("unk block_state");
        assert_eq!(unk_status.summary, "Blocked: reason unknown");
        assert_eq!(unk_block.summary, "Blocked: reason unknown");
        assert!(!unk_block.needs_human_action);
    }
}
