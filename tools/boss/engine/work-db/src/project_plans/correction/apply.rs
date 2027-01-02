//! Carry a corrected plan onto the tasks created from the applied one.
//!
//! Tasks are found only through the stored entry mappings, never by title. A
//! task that is under way or hand-edited is left exactly as it is, including
//! its prerequisites, and the proposed change goes to the owner.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result};
use boss_engine_planner_validation::plan_projection::{ProjectedEntry, project_entry};
use boss_protocol::{
    CreateChoreInput, CreateTaskInput, CreationTrigger, PlanEntryContinuation, ProjectPlan, Task, TaskKind,
};
use rusqlite::{OptionalExtension, Transaction, params};

use super::decisions::Proposal;
use super::{
    CREATED_VIA_ENGINE_AUTO, EntryFate, MatchedEntry, archive_reason, correction_basis, diff_plan, entry_id,
    hand_edited, mapped_task, pr_label, record_correction_history, task_is_underway, upsert_mapping,
};
use crate::add_dependency_edge_in_tx;
use crate::dep_helpers::{maybe_engine_block_dependent, maybe_engine_unblock_dependent};
use crate::event_publish::PendingEvents;
use crate::insert_helpers::{insert_chore_in_tx, insert_task_in_tx};
use crate::project_plans::query_task;
use crate::work_dependencies::{RELATION_BLOCKS, RELATION_MERGE_ORDER, delete_edge, dependents_of, insert_edge};

/// What an apply could not do on its own.
#[derive(Default)]
pub(super) struct ApplyOutcome {
    pub proposals: Vec<Proposal>,
    /// Tasks dropped from the plan that stay open, and are held, because
    /// unstarted work outside the plan still waits on them.
    pub keep_gating: Vec<String>,
    /// Applied entries with no known task, which were therefore left alone.
    pub unidentified: Vec<String>,
}

/// One merged correction: the plan the tasks came from and its replacement.
#[derive(Clone, Copy, bon::Builder)]
#[builder(on(String, into))]
pub(super) struct Correction<'a> {
    pub design: &'a Task,
    pub applied: &'a ProjectPlan,
    pub new: &'a ProjectPlan,
    pub continues: &'a [PlanEntryContinuation],
    pub pr_url: &'a str,
    pub pr_sha: Option<&'a str>,
    pub now: &'a str,
}

/// A task mapped from an applied entry, as it was before anything changed.
struct Before {
    task: Task,
    underway: bool,
    edited: bool,
}

impl Before {
    fn protected(&self) -> bool {
        self.underway || self.edited
    }
}

fn endpoint_task(endpoint: &str, plan: &ProjectPlan, tasks: &HashMap<usize, String>) -> Option<String> {
    let endpoint = endpoint.trim();
    for (index, entry) in plan.entries.iter().enumerate() {
        if entry.edge_aliases().any(|alias| alias == endpoint) || entry_id(entry) == Some(endpoint) {
            return tasks.get(&index).cloned();
        }
    }
    // Anything else names a task outside the plan.
    Some(endpoint.to_owned())
}

fn plan_edges(plan: &ProjectPlan, tasks: &HashMap<usize, String>) -> BTreeSet<(String, String)> {
    plan.edges
        .iter()
        .filter_map(|edge| {
            Some((
                endpoint_task(&edge.dependent, plan, tasks)?,
                endpoint_task(&edge.prerequisite, plan, tasks)?,
            ))
        })
        .collect()
}

fn merge_order_pairs(plan: &ProjectPlan, tasks: &HashMap<usize, String>) -> BTreeSet<(String, String)> {
    plan.merge_order_hints
        .iter()
        .filter_map(|hint| {
            let a = endpoint_task(&hint.task_a, plan, tasks)?;
            let b = endpoint_task(&hint.task_b, plan, tasks)?;
            (a != b).then(|| if a < b { (a, b) } else { (b, a) })
        })
        .collect()
}

pub(super) fn apply_plan_to_tasks(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    ctx: &Correction<'_>,
) -> Result<ApplyOutcome> {
    let Correction {
        design,
        applied,
        new,
        continues,
        pr_url,
        now,
        ..
    } = *ctx;
    let diff = diff_plan(applied, new, continues).map_err(anyhow::Error::msg)?;

    // Capture every old entry's task before anything is mutated.
    let mut old_tasks: HashMap<usize, String> = HashMap::new();
    let mut unidentified = Vec::new();
    let mut before: HashMap<String, Before> = HashMap::new();
    for entry in &diff.matched {
        let Some(old_index) = entry.old_index else { continue };
        let Some((task_id, name, description, priority)) = mapped_task(tx, &design.id, &entry.key)? else {
            unidentified.push(applied.entries[old_index].title.trim().to_owned());
            continue;
        };
        let Some(task) = query_task(tx, &task_id)? else {
            continue;
        };
        let underway = task_is_underway(tx, &task)?;
        let edited = hand_edited(&task, &name, &description, &priority);
        old_tasks.insert(old_index, task_id.clone());
        before.insert(task_id, Before { task, underway, edited });
    }

    let mut out = ApplyOutcome {
        unidentified,
        ..Default::default()
    };
    let human_steps_enabled = crate::project_plans::project_plan_human_steps_enabled(tx)?;
    let mut new_tasks: HashMap<usize, String> = HashMap::new();
    let mut archived: HashSet<String> = HashSet::new();
    let mut replacements: HashMap<String, String> = HashMap::new();
    let mut renames: Vec<(String, String)> = Vec::new();
    let mut created: Vec<(String, String)> = Vec::new();

    // Dropped entries first: whether one can be archived depends on the new
    // plan's edges from outside the plan.
    let planned_new: HashSet<String> = new.edges.iter().map(|edge| edge.dependent.trim().to_owned()).collect();
    let mapped_ids: HashSet<String> = old_tasks.values().cloned().collect();

    for entry in &diff.matched {
        match entry.fate {
            EntryFate::Unchanged | EntryFate::Changed => {
                let (Some(old_index), Some(new_index)) = (entry.old_index, entry.new_index) else {
                    continue;
                };
                let Some(task_id) = old_tasks.get(&old_index).cloned() else {
                    continue;
                };
                let target = apply_matched(
                    tx,
                    pending,
                    ctx,
                    entry,
                    &before[&task_id],
                    human_steps_enabled,
                    &mut out,
                )?;
                if target != task_id {
                    archived.insert(task_id.clone());
                    replacements.insert(task_id.clone(), target.clone());
                }
                new_tasks.insert(new_index, target);
                // The mapping follows the entry to its new key, whether or
                // not the task could be updated.
                if let Some(new_key) = entry.new_key.as_ref().filter(|key| **key != entry.key) {
                    renames.push((entry.key.clone(), new_key.clone()));
                }
            }
            EntryFate::Added => {
                let Some(new_index) = entry.new_index else { continue };
                // Match first materialization: with the switch off, omit a
                // new human step instead of filing it as worker work.
                if !human_steps_enabled && ctx.new.entries[new_index].human_step.is_some() {
                    continue;
                }
                let task = create_from_entry(tx, pending, ctx, new_index)?;
                let key = entry.new_key.clone().unwrap_or_else(|| entry.key.clone());
                created.push((key, task.id.clone()));
                new_tasks.insert(new_index, task.id);
            }
            EntryFate::Dropped => {
                let Some(old_index) = entry.old_index else { continue };
                let Some(task_id) = old_tasks.get(&old_index) else {
                    continue;
                };
                let prior = &before[task_id];
                let mut kept_outside = Vec::new();
                for edge in dependents_of(tx, task_id, Some(RELATION_BLOCKS))? {
                    if mapped_ids.contains(&edge.dependent_id) {
                        continue;
                    }
                    let Some(dependent) = query_task(tx, &edge.dependent_id)? else {
                        continue;
                    };
                    if dependent.status.is_terminal() {
                        continue;
                    }
                    let replaced = planned_new.contains(&dependent.id);
                    if !replaced || task_is_underway(tx, &dependent)? {
                        kept_outside.push(dependent);
                    }
                }
                let keep = prior.protected() || prior.task.is_parked();
                // Rows for dropped entries leave the key space so a new entry
                // with the same title cannot overwrite them.
                if keep {
                    out.proposals.push(Proposal::dropped(&prior.task));
                    renames.push((entry.key.clone(), format!("dropped:{task_id}")));
                    continue;
                }
                let unstarted_waiting: Vec<&Task> = kept_outside
                    .iter()
                    .filter(|task| !task_is_underway(tx, task).unwrap_or(true))
                    .collect();
                for dependent in &kept_outside {
                    out.proposals.push(Proposal::waits_on_dropped(
                        dependent,
                        prior.task.id.clone(),
                        format!(
                            "It waits on `{}`, which the plan no longer contains.",
                            prior.task.name.trim()
                        ),
                    ));
                }
                if unstarted_waiting.is_empty() {
                    archive_unstarted(tx, task_id, pr_url, now)?;
                    archived.insert(task_id.clone());
                    tx.execute(
                        "DELETE FROM project_plan_entry_tasks WHERE design_task_id = ?1 AND entry_key = ?2",
                        params![design.id, entry.key],
                    )?;
                } else {
                    out.keep_gating.push(task_id.clone());
                    renames.push((entry.key.clone(), format!("dropped:{task_id}")));
                }
            }
        }
    }

    move_mappings(tx, &design.id, &renames)?;
    for (key, task_id) in created {
        let task = query_task(tx, &task_id)?.context("created plan-correction task disappeared")?;
        upsert_mapping(tx, &design.id, &key, &task)?;
    }

    rewire_blocks(
        tx,
        pending,
        ctx,
        EdgeChange {
            old: plan_edges(applied, &old_tasks),
            new: plan_edges(new, &new_tasks),
            before: &before,
            archived: &archived,
        },
        &replacements,
        &mut out,
    )?;

    let old_order = merge_order_pairs(applied, &old_tasks);
    let new_order = merge_order_pairs(new, &new_tasks);
    for (a, b) in old_order.difference(&new_order) {
        delete_edge(tx, a, b, RELATION_MERGE_ORDER)?;
        delete_edge(tx, b, a, RELATION_MERGE_ORDER)?;
    }
    for (a, b) in new_order.difference(&old_order) {
        insert_edge(tx, b, a, RELATION_MERGE_ORDER, now)?;
    }
    Ok(out)
}

/// Update the task behind a matched entry. Returns the task that now stands
/// for the entry, which differs only when the entry moved to another product.
fn apply_matched(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    ctx: &Correction<'_>,
    matched: &MatchedEntry,
    prior: &Before,
    human_steps_enabled: bool,
    out: &mut ApplyOutcome,
) -> Result<String> {
    let task_id = prior.task.id.clone();
    if matched.fate == EntryFate::Unchanged {
        return Ok(task_id);
    }
    let (Some(old_index), Some(new_index)) = (matched.old_index, matched.new_index) else {
        return Ok(task_id);
    };
    let old_entry = &ctx.applied.entries[old_index];
    let entry = &ctx.new.entries[new_index];
    let projected = project_entry(entry, new_index);
    if !human_steps_enabled && projected.human_driven {
        // Leave the mapped task as it is: rewriting it would file worker
        // work for a human step, and treating the entry as dropped would
        // archive it.
        return Ok(task_id);
    }
    if prior.protected() {
        let mut proposal = Proposal::changed(&prior.task, &projected);
        if prior.task.human_driven != projected.human_driven {
            proposal.notes.push(if projected.human_driven {
                "The corrected plan makes this a human-driven task; no worker is started for it.".to_owned()
            } else {
                "The corrected plan makes this ordinary worker work rather than a human-driven task.".to_owned()
            });
        }
        out.proposals.push(proposal);
        return Ok(task_id);
    }
    if let Some(owner) = other_product(tx, ctx.design, projected.target_repo_remote_url.as_deref())?
        && prior.task.product_id != owner
    {
        let moved = create_from_entry(tx, pending, ctx, new_index)?;
        crate::parking::copy_effective_parking(tx, &task_id, &moved.id, ctx.now)?;
        archive_unstarted(tx, &task_id, ctx.pr_url, ctx.now)?;
        tx.execute(
            "UPDATE project_plan_entry_tasks
             SET task_id = ?3, last_engine_name = ?4, last_engine_description = ?5,
                 last_engine_priority = ?6, last_engine_effort = ?7
             WHERE design_task_id = ?1 AND entry_key = ?2",
            params![
                ctx.design.id,
                matched.key,
                moved.id,
                moved.name,
                moved.description,
                moved.priority,
                moved.effort_level.as_ref().map(ToString::to_string),
            ],
        )?;
        return Ok(moved.id);
    }

    let (description, _, _) =
        boss_engine_effort::resolve_effort_provenance_for_create(projected.description.clone(), None, None);
    crate::task_status_audit::execute(
        tx,
        &correction_basis(ctx.pr_url),
        "engine",
        "UPDATE tasks
         SET name = ?2, description = ?3, effort_level = ?4, deferred = ?5,
             human_driven = ?6, autostart = CASE WHEN ?6 = 1 THEN 0 ELSE autostart END,
             updated_at = ?7, last_status_actor = 'engine'
         WHERE id = ?1",
        params![
            task_id,
            projected.name.trim(),
            description.trim(),
            projected.effort.as_str(),
            projected.deferred,
            projected.human_driven as i64,
            ctx.now
        ],
    )?;
    if old_entry.kind != entry.kind {
        let kind = if projected.kind == TaskKind::Investigation {
            "investigation"
        } else {
            "project_task"
        };
        tx.execute("UPDATE tasks SET kind = ?2 WHERE id = ?1", params![task_id, kind])?;
    }
    if old_entry.ordinal != entry.ordinal {
        tx.execute(
            "UPDATE tasks SET ordinal = ?2 WHERE id = ?1 AND project_id IS NOT NULL",
            params![task_id, projected.ordinal],
        )?;
    }
    if old_entry.target_repo_remote_url != entry.target_repo_remote_url {
        crate::project_plans::repositories::apply_plan_repository_in_tx(
            tx,
            pending,
            &task_id,
            projected.target_repo_remote_url.as_deref(),
            true,
        )?;
    }
    record_correction_history(tx, &task_id, projected.name.trim(), ctx.pr_url, ctx.now)?;
    let updated = query_task(tx, &task_id)?.context("corrected task disappeared")?;
    // Baselines follow only what the engine just wrote; priority stays.
    tx.execute(
        "UPDATE project_plan_entry_tasks
         SET last_engine_name = ?3, last_engine_description = ?4, last_engine_effort = ?5
         WHERE design_task_id = ?1 AND entry_key = ?2",
        params![
            ctx.design.id,
            matched.key,
            updated.name,
            updated.description,
            updated.effort_level.as_ref().map(ToString::to_string),
        ],
    )?;
    Ok(task_id)
}

/// The other product that owns `repository`, when the design's does not.
fn other_product(tx: &Transaction<'_>, design: &Task, repository: Option<&str>) -> Result<Option<String>> {
    let Some(repository) = repository.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if !crate::project_plans::repositories::enabled(tx)? {
        return Ok(None);
    }
    let owner = crate::bg_cross_product_target::require_unique_repo_owner(tx, repository)
        .with_context(|| format!("project plan target repository `{repository}`"))?;
    Ok((owner.id != design.product_id).then_some(owner.id))
}

fn create_from_entry(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    ctx: &Correction<'_>,
    index: usize,
) -> Result<Task> {
    let plan = ctx.new;
    let entry: ProjectedEntry = project_entry(&plan.entries[index], index);
    let trigger = CreationTrigger::ApprovedDesignPlan {
        design_task_id: ctx.design.id.clone(),
        plan_proposal_id: None,
        approved_by: None,
        approved_at: Some(ctx.now.to_owned()),
        design_doc: None,
        planner_run_id: None,
    };
    let repository = entry.target_repo_remote_url.clone();
    // The repository is declared below: a product with its own repository
    // refuses a per-task override at insert.
    let created = match other_product(tx, ctx.design, repository.as_deref())? {
        // A project belongs to one product, so work for another product's
        // repository is filed there without it.
        Some(product_id) => insert_chore_in_tx(
            tx,
            CreateChoreInput::builder()
                .product_id(product_id)
                .name(entry.name.trim())
                .description(entry.description.clone())
                .effort_level(entry.effort)
                .autostart(false)
                .deferred(entry.deferred)
                .human_driven(entry.human_driven)
                .force_duplicate(true)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            trigger,
        )?,
        None => insert_task_in_tx(
            tx,
            CreateTaskInput::builder()
                .product_id(ctx.design.product_id.clone())
                .project_id(
                    ctx.design
                        .project_id
                        .clone()
                        .context("design task is not attached to a project")?,
                )
                .name(entry.name.trim())
                .description(entry.description.clone())
                .effort_level(entry.effort)
                .autostart(false)
                .deferred(entry.deferred)
                .human_driven(entry.human_driven)
                .force_duplicate(true)
                .created_via(CREATED_VIA_ENGINE_AUTO)
                .build(),
            trigger,
        )?,
    };
    if entry.kind == TaskKind::Investigation {
        tx.execute("UPDATE tasks SET kind = 'investigation' WHERE id = ?1", [&created.id])?;
    }
    if plan.entries[index].ordinal.is_some() {
        tx.execute(
            "UPDATE tasks SET ordinal = ?2 WHERE id = ?1 AND project_id IS NOT NULL",
            params![created.id, entry.ordinal],
        )?;
    }
    crate::project_plans::repositories::apply_plan_repository_in_tx(
        tx,
        pending,
        &created.id,
        repository.as_deref(),
        true,
    )?;
    record_correction_history(tx, &created.id, entry.name.trim(), ctx.pr_url, ctx.now)?;
    query_task(tx, &created.id)?.context("created plan-correction task disappeared")
}

fn archive_unstarted(tx: &Transaction<'_>, task_id: &str, pr_url: &str, now: &str) -> Result<()> {
    crate::task_status_audit::execute(
        tx,
        &correction_basis(pr_url),
        "engine",
        "UPDATE tasks
         SET status = 'archived', archived_reason = ?2, archived_at = ?3,
             archived_by = 'engine_status_change', autostart = 0,
             last_status_actor = 'engine', updated_at = ?3
         WHERE id = ?1",
        params![task_id, archive_reason(pr_url), now],
    )?;
    Ok(())
}

/// Re-key mapping rows in two steps so swapped keys cannot collide.
fn move_mappings(tx: &Transaction<'_>, design_task_id: &str, renames: &[(String, String)]) -> Result<()> {
    for (old, _) in renames {
        tx.execute(
            "UPDATE project_plan_entry_tasks SET entry_key = 'moving:' || entry_key
             WHERE design_task_id = ?1 AND entry_key = ?2",
            params![design_task_id, old],
        )?;
    }
    for (old, new) in renames {
        tx.execute(
            "UPDATE OR REPLACE project_plan_entry_tasks SET entry_key = ?3
             WHERE design_task_id = ?1 AND entry_key = ?2",
            params![design_task_id, format!("moving:{old}"), new],
        )?;
    }
    Ok(())
}

/// The dependency graphs on both sides of a correction, as task ids.
struct EdgeChange<'a> {
    old: BTreeSet<(String, String)>,
    new: BTreeSet<(String, String)>,
    before: &'a HashMap<String, Before>,
    archived: &'a HashSet<String>,
}

/// Apply the difference between two dependency graphs, one dependent at a
/// time. A dependent that is under way or hand-edited keeps every edge it has.
fn rewire_blocks(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    ctx: &Correction<'_>,
    edges: EdgeChange<'_>,
    replacements: &HashMap<String, String>,
    out: &mut ApplyOutcome,
) -> Result<()> {
    let EdgeChange {
        mut old,
        mut new,
        before,
        archived,
    } = edges;
    for (old_id, new_id) in replacements {
        for edge in dependents_of(tx, old_id, Some(RELATION_BLOCKS))? {
            old.insert((edge.dependent_id.clone(), old_id.clone()));
            new.insert((edge.dependent_id, new_id.clone()));
        }
    }
    // Edges onto archived tasks from outside the plan are obsolete too when
    // the new plan says where that work waits now.
    let replaced: HashSet<&str> = new.iter().map(|(dependent, _)| dependent.as_str()).collect();
    for task_id in archived {
        if replacements.contains_key(task_id) {
            continue;
        }
        for edge in dependents_of(tx, task_id, Some(RELATION_BLOCKS))? {
            if replaced.contains(edge.dependent_id.as_str()) {
                old.insert((edge.dependent_id, task_id.clone()));
            }
        }
    }
    let mut changes: BTreeMap<&str, (Vec<&str>, Vec<&str>)> = BTreeMap::new();
    for (dependent, prerequisite) in old.difference(&new) {
        changes.entry(dependent).or_default().0.push(prerequisite);
    }
    for (dependent, prerequisite) in new.difference(&old) {
        changes.entry(dependent).or_default().1.push(prerequisite);
    }
    for (dependent, (removed, added)) in changes {
        let Some(task) = query_task(tx, dependent)? else {
            continue;
        };
        let protected = match before.get(dependent) {
            Some(prior) => prior.protected(),
            None => task_is_underway(tx, &task)?,
        };
        if protected && !archived.contains(dependent) {
            let mut stmt = tx.prepare(
                "SELECT prerequisite_id FROM work_item_dependencies
                 WHERE dependent_id = ?1 AND relation = 'blocks'",
            )?;
            let mut proposed: BTreeSet<String> = stmt
                .query_map([dependent], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            for prerequisite in &removed {
                proposed.remove(*prerequisite);
            }
            for prerequisite in &added {
                proposed.insert((*prerequisite).to_owned());
            }
            let mut proposed_names: Vec<String> = proposed
                .into_iter()
                .map(|id| Ok(query_task(tx, &id)?.map_or(id, |task| task.name)))
                .collect::<Result<_>>()?;
            proposed_names.sort();
            Proposal::merge_dependencies(&mut out.proposals, &task, proposed_names);
            continue;
        }
        let mut removed_any = false;
        for prerequisite in removed {
            removed_any |= delete_edge(tx, dependent, prerequisite, RELATION_BLOCKS)?;
        }
        if archived.contains(dependent) {
            continue;
        }
        for prerequisite in added {
            let exists: bool = tx
                .query_row("SELECT 1 FROM tasks WHERE id = ?1", [prerequisite], |_| Ok(true))
                .optional()?
                .unwrap_or(false);
            if !exists {
                continue;
            }
            if let Err(err) = add_dependency_edge_in_tx(pending, tx, dependent, prerequisite, RELATION_BLOCKS, ctx.now)
            {
                out.proposals.push(Proposal::note(
                    &task,
                    format!(
                        "A new prerequisite could not be added on {}: {err}",
                        pr_label(Some(ctx.pr_url))
                    ),
                ));
            }
        }
        if removed_any {
            maybe_engine_unblock_dependent(pending, tx, dependent, ctx.now)?;
        }
        maybe_engine_block_dependent(pending, tx, dependent, ctx.now)?;
    }
    Ok(())
}

/// End keep-gating holds whose dropped tasks no longer have unstarted outside
/// waiters. `design_task_id` and `held_task_id` limit the scan; `skip_dependent`
/// treats that waiter as already resolved (the owner answered its decision).
pub(super) fn settle_keep_gating_holds_in_tx(
    tx: &Transaction<'_>,
    pending: &mut PendingEvents,
    now: &str,
    design_task_id: Option<&str>,
    held_task_id: Option<&str>,
    skip_dependent: Option<&str>,
) -> Result<()> {
    if !super::correction_enabled(tx)? {
        return Ok(());
    }
    let holds: Vec<(String, Option<String>)> = match (design_task_id, held_task_id) {
        (Some(design_id), Some(task_id)) => {
            let mut stmt = tx.prepare(
                "SELECT task_id, pr_url FROM project_plan_holds
                 WHERE design_task_id = ?1 AND task_id = ?2 AND correction_work_item_id = design_task_id",
            )?;
            let rows = stmt.query_map(params![design_id, task_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        }
        (Some(design_id), None) => {
            let mut stmt = tx.prepare(
                "SELECT task_id, pr_url FROM project_plan_holds
                 WHERE design_task_id = ?1 AND correction_work_item_id = design_task_id",
            )?;
            let rows = stmt.query_map([design_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        }
        (None, Some(task_id)) => {
            let mut stmt = tx.prepare(
                "SELECT task_id, pr_url FROM project_plan_holds
                 WHERE task_id = ?1 AND correction_work_item_id = design_task_id",
            )?;
            let rows = stmt.query_map([task_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        }
        (None, None) => {
            let mut stmt = tx.prepare(
                "SELECT task_id, pr_url FROM project_plan_holds
                 WHERE correction_work_item_id = design_task_id",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        }
    };
    for (task_id, pr_url) in holds {
        let waiters = dependents_of(tx, &task_id, Some(RELATION_BLOCKS))?;
        let mut remaining = false;
        for edge in &waiters {
            if skip_dependent == Some(edge.dependent_id.as_str()) {
                continue;
            }
            let Some(dependent) = query_task(tx, &edge.dependent_id)? else {
                continue;
            };
            if dependent.status.is_terminal() {
                continue;
            }
            if task_is_underway(tx, &dependent)? {
                continue;
            }
            remaining = true;
            break;
        }
        if remaining {
            continue;
        }
        archive_unstarted(tx, &task_id, pr_url.as_deref().unwrap_or(""), now)?;
        tx.execute("DELETE FROM project_plan_holds WHERE task_id = ?1", [&task_id])?;
        for edge in waiters {
            maybe_engine_unblock_dependent(pending, tx, &edge.dependent_id, now)?;
        }
        crate::project_plans::stage_task_board_change(pending, tx, &task_id)?;
    }
    Ok(())
}
