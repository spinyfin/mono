//! Validation for design-worker-submitted project plans.
//!
//! This is the one authoritative rule set for `boss propose project-plan`.
//! It intentionally reuses the planner's existing footprint parser and cycle
//! detector rather than maintaining a second copy of those rules.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    EffortLevel, ProjectPlan, ProjectPlanValidationContext, ProposalFieldError, ProposedEdge, TaskKind,
};

use super::{DEFAULT_MAX_TASKS, detect_cycle, footprint::validate_task_footprint_with_bypass_source};

const HUMAN_STEP_BAR: &str = "A human step is reserved for required setup that only a person can do (signing in to an account, accepting terms, creating or exporting a credential, buying something, or touching a device), where the work does not function or cannot be completed without it. Never use it for verifying, testing, reviewing, trying it out, watching results, measuring, taking screenshots, deciding later, merging a PR, or optional improvements. Bundle one setup into one task with a checklist.";

/// Validate every rule of the project-plan contract, accumulating all
/// violations so a design worker can fix the whole plan in one retry.
///
/// Schema/deserialization errors are handled by the proposal-validation
/// layer before this function is called; by the time a typed `ProjectPlan`
/// reaches here, all required fields and enum values are present.
pub fn validate_project_plan(plan: &ProjectPlan, context: &ProjectPlanValidationContext) -> Vec<ProposalFieldError> {
    validate_project_plan_with_max_tasks(plan, context, DEFAULT_MAX_TASKS)
}

/// Validate a [`ProjectPlan`] against an explicit `max_tasks` cap (e.g. from
/// `boss project plan --cap`).
pub fn validate_project_plan_with_max_tasks(
    plan: &ProjectPlan,
    context: &ProjectPlanValidationContext,
    max_tasks: usize,
) -> Vec<ProposalFieldError> {
    validate_project_plan_with_options(plan, context, max_tasks, ProjectPlanValidationOptions::default())
}

/// Opt-in semantics for re-validating an already-stored plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectPlanValidationOptions {
    /// `--force` semantics: a plan entry whose title matches a non-design
    /// existing task will be deduplicated onto that row by the Materializer.
    /// Keep the existing task and all of its edges in the validation graph,
    /// treat it as the same node as the entry, and suppress only the expected
    /// duplicate-title and alias errors for that pairing. Design-task title
    /// collisions are never deduplicated.
    pub force_dedup_existing_titles: bool,
    /// When false, reject any entry carrying `human_step`: the
    /// `project_plan_human_steps` kill switch is off. Defaults on.
    pub human_steps_enabled: bool,
}

impl Default for ProjectPlanValidationOptions {
    fn default() -> Self {
        Self {
            force_dedup_existing_titles: false,
            human_steps_enabled: true,
        }
    }
}

/// Validate with explicit options for a stored-plan force re-populate.
pub fn validate_project_plan_with_options(
    plan: &ProjectPlan,
    context: &ProjectPlanValidationContext,
    max_tasks: usize,
    options: ProjectPlanValidationOptions,
) -> Vec<ProposalFieldError> {
    let mut errors = Vec::new();

    if plan.notes.trim().is_empty() {
        errors.push(ProposalFieldError::new(
            "notes",
            "provide the breakdown size justification",
        ));
    }
    if plan.entries.is_empty() {
        errors.push(ProposalFieldError::new(
            "entries",
            "project plan must contain at least one implementation entry",
        ));
    }
    if plan.entries.len() > max_tasks {
        errors.push(ProposalFieldError::new(
            "entries",
            format!(
                "project plan has {} entries; the planner maximum is {max_tasks}",
                plan.entries.len()
            ),
        ));
    }

    let mut seen_ids: HashSet<String> = HashSet::new();
    for (index, entry) in plan.entries.iter().enumerate() {
        let Some(id) = entry.id.as_deref().map(str::trim).filter(|id| !id.is_empty()) else {
            continue;
        };
        if !seen_ids.insert(id.to_owned()) {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].id"),
                format!("duplicate plan entry id `{id}`; each id must be unique"),
            ));
        }
    }

    // Reference aliases: an entry's title and optional handle. Edge endpoints
    // may name either, and may also name an existing task by id or title.
    let mut entry_aliases: HashMap<String, usize> = HashMap::new();
    let mut existing_aliases: HashMap<String, usize> = HashMap::new();
    let mut title_owner: HashMap<String, usize> = HashMap::new();
    let existing_names: HashMap<&str, &str> = context
        .existing_tasks
        .iter()
        .map(|task| (task.name.trim(), task.id.as_str()))
        .collect();

    // Under `--force`, the Materializer deduplicates an entry onto an
    // existing task with the same trimmed title. Build that pairing before
    // validation so the entry and row share one graph node, while every
    // existing row and edge remains visible to cycle detection. A title
    // collision with the design task is never dedupable.
    let mut dedup_entry_to_existing: HashMap<usize, usize> = HashMap::new();
    let mut dedup_existing_to_entry: HashMap<usize, usize> = HashMap::new();
    if options.force_dedup_existing_titles {
        for (entry_index, entry) in plan.entries.iter().enumerate() {
            let title = entry.title.trim();
            let matches: Vec<usize> = context
                .existing_tasks
                .iter()
                .enumerate()
                .filter(|(_, task)| task.name.trim() == title)
                .map(|(index, _)| index)
                .collect();
            if !matches.is_empty()
                && matches
                    .iter()
                    .all(|index| context.existing_tasks[*index].id.trim() != context.design_task_id.trim())
            {
                let existing_index = matches[0];
                dedup_entry_to_existing.insert(entry_index, existing_index);
                dedup_existing_to_entry.insert(existing_index, entry_index);
            }
        }
    }

    for (index, entry) in plan.entries.iter().enumerate() {
        let title = entry.title.trim();
        if title.is_empty() {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].title"),
                "must not be empty",
            ));
        } else {
            if let Some(previous) = title_owner.insert(title.to_owned(), index) {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}].title"),
                    format!(
                        "duplicate title `{title}`; entry titles must be unique (also used by entries[{previous}])"
                    ),
                ));
            }
            if let Some(existing_id) = existing_names.get(title)
                && !dedup_entry_to_existing.contains_key(&index)
            {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}].title"),
                    format!("title `{title}` duplicates existing task `{existing_id}` in this project"),
                ));
            }
        }

        if entry.human_step.is_some() && !options.human_steps_enabled {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].human_step"),
                "human steps are disabled by `project_plan_human_steps`; remove this entry from the plan",
            ));
        }
        if let Some(step) = &entry.human_step {
            if entry.kind != TaskKind::ProjectTask {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}].kind"),
                    format!(
                        "`{}` is not valid for a human step; human steps are created as `project_task` rows with `human_driven = true`",
                        entry.kind
                    ),
                ));
            }
            for (field, value, requirement) in [
                ("action", &step.action, "must not be empty"),
                (
                    "why_required",
                    &step.why_required,
                    "must explain what stays broken or switched off without this step",
                ),
                (
                    "why_human",
                    &step.why_human,
                    "must explain why an agent cannot do this with the access it has",
                ),
                (
                    "done_when",
                    &step.done_when,
                    "must describe the specific end condition showing the step is finished",
                ),
            ] {
                if value.trim().is_empty() {
                    errors.push(ProposalFieldError::new(
                        format!("entries[{index}].human_step.{field}"),
                        format!("{requirement}. {HUMAN_STEP_BAR}"),
                    ));
                }
            }
        } else {
            if !matches!(entry.kind, TaskKind::ProjectTask | TaskKind::Investigation) {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}].kind"),
                    format!(
                        "`{}` is not an implementation kind; use `project_task` or `investigation`",
                        entry.kind
                    ),
                ));
            }
            if entry.effort == EffortLevel::Max {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}].effort"),
                    "`max` is reserved for humans; use `trivial`, `small`, `medium`, or `large`",
                ));
            }
        }
        if entry.reasoning.trim().is_empty() {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].reasoning"),
                "must not be empty",
            ));
        }
        if entry.description.trim().is_empty() {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].description"),
                "must not be empty",
            ));
        }
        if let Some(repository) = entry.target_repo_remote_url.as_deref()
            && repository.trim().is_empty()
        {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].target_repo_remote_url"),
                "must not be blank; omit it to inherit the design repository",
            ));
        }

        if let Some(handle) = entry.handle.as_deref()
            && handle.trim().is_empty()
        {
            errors.push(ProposalFieldError::new(
                format!("entries[{index}].handle"),
                "must not be empty when provided",
            ));
        }
        for alias in entry.edge_aliases() {
            if alias.is_empty() {
                continue;
            }
            if let Some(previous) = entry_aliases.insert(alias.to_owned(), index)
                && previous != index
            {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}]"),
                    format!("edge reference `{alias}` is ambiguous: used by entries[{previous}] and entries[{index}]"),
                ));
            }
        }

        // Size and file estimates apply only to code entries, not human steps.
        if entry.human_step.is_some() {
            continue;
        }

        // Reuse the planner's exact per-entry footprint checks against the
        // structured block. Scan the free-form description only for a
        // mechanical-refactor bypass so labels or fences in the prose cannot
        // duplicate or hide required fields.
        if let Err(reasons) = validate_task_footprint_with_bypass_source(
            &entry.render_footprint_markdown(),
            Some(entry.description.as_str()),
        ) {
            for reason in reasons {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}]"),
                    format!("{}: {reason}", if title.is_empty() { "entry" } else { title }),
                ));
            }
        }
    }

    for (index, task) in context.existing_tasks.iter().enumerate() {
        for alias in [task.id.trim(), task.name.trim()] {
            if alias.is_empty() {
                continue;
            }
            if let Some(entry_index) = entry_aliases.get(alias)
                && dedup_existing_to_entry.get(&index) != Some(entry_index)
            {
                errors.push(ProposalFieldError::new(
                    format!("entries[{entry_index}]"),
                    format!(
                        "edge reference `{alias}` is ambiguous between this entry and existing task `{}`",
                        task.id
                    ),
                ));
            }
            existing_aliases.entry(alias.to_owned()).or_insert(index);
        }
    }

    let resolve = |endpoint: &str| -> Option<(String, String)> {
        let endpoint = endpoint.trim();
        if let Some(index) = entry_aliases.get(endpoint) {
            let entry = &plan.entries[*index];
            return Some((format!("entry:{index}"), entry.title.trim().to_owned()));
        }
        if let Some(index) = existing_aliases.get(endpoint) {
            if let Some(entry_index) = dedup_existing_to_entry.get(index) {
                let entry = &plan.entries[*entry_index];
                return Some((format!("entry:{entry_index}"), entry.title.trim().to_owned()));
            }
            let task = &context.existing_tasks[*index];
            return Some((format!("existing:{}", task.id), task.name.clone()));
        }
        None
    };

    let mut canonical_edges: Vec<ProposedEdge> = Vec::new();
    for (index, edge) in plan.edges.iter().enumerate() {
        let dependent = resolve(&edge.dependent);
        let prerequisite = resolve(&edge.prerequisite);
        if dependent.is_none() {
            errors.push(ProposalFieldError::new(
                format!("edges[{index}].dependent"),
                format!("unknown entry or existing task `{}`", edge.dependent.trim()),
            ));
        }
        if prerequisite.is_none() {
            errors.push(ProposalFieldError::new(
                format!("edges[{index}].prerequisite"),
                format!("unknown entry or existing task `{}`", edge.prerequisite.trim()),
            ));
        }
        if let (Some((dependent_id, dependent_name)), Some((prerequisite_id, _))) = (&dependent, &prerequisite) {
            if dependent_id == prerequisite_id {
                errors.push(ProposalFieldError::new(
                    format!("edges[{index}]"),
                    format!("self-edge on `{dependent_name}` is not allowed"),
                ));
                continue;
            }
            canonical_edges.push(ProposedEdge {
                dependent: dependent_id.clone(),
                prerequisite: prerequisite_id.clone(),
            });
        }
    }

    for (index, hint) in plan.merge_order_hints.iter().enumerate() {
        let a = resolve(&hint.task_a);
        let b = resolve(&hint.task_b);
        if a.is_none() {
            errors.push(ProposalFieldError::new(
                format!("merge_order_hints[{index}].task_a"),
                format!("unknown entry or existing task `{}`", hint.task_a.trim()),
            ));
        }
        if b.is_none() {
            errors.push(ProposalFieldError::new(
                format!("merge_order_hints[{index}].task_b"),
                format!("unknown entry or existing task `{}`", hint.task_b.trim()),
            ));
        }
        if let (Some((a_id, a_name)), Some((b_id, _))) = (&a, &b)
            && a_id == b_id
        {
            errors.push(ProposalFieldError::new(
                format!("merge_order_hints[{index}]"),
                format!("merge-order hint must name two different entries, got `{a_name}` twice"),
            ));
        }
    }

    let mut display_by_canonical: HashMap<String, String> = HashMap::new();
    let mut canonical_nodes = Vec::new();
    for (index, entry) in plan.entries.iter().enumerate() {
        let canonical = format!("entry:{index}");
        display_by_canonical.insert(canonical.clone(), entry.title.trim().to_owned());
        canonical_nodes.push(canonical);
    }
    for (index, task) in context.existing_tasks.iter().enumerate() {
        if dedup_existing_to_entry.contains_key(&index) {
            continue;
        }
        let canonical = format!("existing:{}", task.id);
        display_by_canonical.insert(canonical.clone(), task.name.clone());
        canonical_nodes.push(canonical);
    }
    let known: HashSet<&str> = canonical_nodes.iter().map(String::as_str).collect();
    let existing_index_by_id: HashMap<&str, usize> = context
        .existing_tasks
        .iter()
        .enumerate()
        .map(|(index, task)| (task.id.as_str(), index))
        .collect();
    for (index, task) in context.existing_tasks.iter().enumerate() {
        let dependent = dedup_existing_to_entry
            .get(&index)
            .map(|entry_index| format!("entry:{entry_index}"))
            .unwrap_or_else(|| format!("existing:{}", task.id));
        for prerequisite in &task.prerequisite_task_ids {
            let prerequisite = existing_index_by_id
                .get(prerequisite.as_str())
                .and_then(|existing_index| dedup_existing_to_entry.get(existing_index))
                // A task outside the project names a plan entry's task by
                // that entry's title or handle.
                .or_else(|| {
                    (!existing_index_by_id.contains_key(prerequisite.as_str()))
                        .then(|| entry_aliases.get(prerequisite.trim()))
                        .flatten()
                })
                .map(|entry_index| format!("entry:{entry_index}"))
                .unwrap_or_else(|| format!("existing:{prerequisite}"));
            if known.contains(prerequisite.as_str()) {
                canonical_edges.push(ProposedEdge {
                    dependent: dependent.clone(),
                    prerequisite,
                });
            }
        }
    }
    if let Some(cycle) = detect_cycle(&known, &canonical_edges) {
        let path = cycle
            .iter()
            .map(|node| display_by_canonical.get(node).cloned().unwrap_or_else(|| node.clone()))
            .collect::<Vec<_>>()
            .join(" -> ");
        errors.push(ProposalFieldError::new(
            "edges",
            format!("dependency cycle detected: {path}"),
        ));
    }

    errors
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_protocol::{ProjectPlanEntry, ProjectPlanExistingTask};

    fn entry(title: &str) -> ProjectPlanEntry {
        ProjectPlanEntry {
            target_repo_remote_url: None,
            handle: None,
            id: None,
            title: title.to_owned(),
            kind: TaskKind::ProjectTask,
            deliverables: vec!["Ship it".to_owned()],
            likely_changed_files: vec!["src/lib.rs".to_owned()],
            estimated_changed_files: 1,
            estimated_changed_lines: 100,
            generated_deletions: None,
            effort: EffortLevel::Small,
            reasoning: "One reviewable unit.".to_owned(),
            description: "Implement the unit.".to_owned(),
            ordinal: None,
            deferred: false,
            human_step: None,
        }
    }

    fn context(existing: &[(&str, &str)]) -> ProjectPlanValidationContext {
        ProjectPlanValidationContext {
            design_task_id: "task_design".to_owned(),
            pr_url: Some("https://github.com/o/r/pull/1".to_owned()),
            pr_head_sha: Some("abc123".to_owned()),
            existing_tasks: existing
                .iter()
                .map(|(id, name)| ProjectPlanExistingTask {
                    id: (*id).to_owned(),
                    name: (*name).to_owned(),
                    prerequisite_task_ids: Vec::new(),
                })
                .collect(),
        }
    }

    fn fields(errors: &[ProposalFieldError]) -> Vec<&str> {
        errors.iter().map(|error| error.field.as_str()).collect()
    }

    fn message<'a>(errors: &'a [ProposalFieldError], field: &str) -> &'a str {
        &errors
            .iter()
            .find(|error| error.field == field)
            .unwrap_or_else(|| panic!("missing {field}; got {errors:?}"))
            .message
    }

    #[test]
    fn valid_plan_with_dependency_on_existing_task_passes() {
        let mut plan = ProjectPlan {
            entries: vec![entry("Add storage"), entry("Wire CLI")],
            edges: vec![ProposedEdge {
                dependent: "Wire CLI".to_owned(),
                prerequisite: "Add storage".to_owned(),
            }],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        assert!(validate_project_plan(&plan, &context(&[])).is_empty());

        plan.edges.push(ProposedEdge {
            dependent: "Wire CLI".to_owned(),
            prerequisite: "task_existing".to_owned(),
        });
        assert!(validate_project_plan(&plan, &context(&[("task_existing", "Existing task")])).is_empty());
    }

    #[test]
    fn force_dedups_non_design_existing_titles_and_resolves_edges_by_existing_id() {
        let plan = ProjectPlan {
            entries: vec![entry("Existing task"), entry("Next")],
            edges: vec![ProposedEdge {
                dependent: "Next".to_owned(),
                prerequisite: "task_existing".to_owned(),
            }],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let context = context(&[("task_existing", "Existing task")]);

        let unforced = validate_project_plan(&plan, &context);
        assert!(message(&unforced, "entries[0].title").contains("duplicates existing task"));
        assert!(unforced.iter().any(|error| error.message.contains("ambiguous")));

        let forced = validate_project_plan_with_options(
            &plan,
            &context,
            DEFAULT_MAX_TASKS,
            ProjectPlanValidationOptions {
                force_dedup_existing_titles: true,
                ..Default::default()
            },
        );
        assert!(forced.is_empty(), "unexpected force-validation errors: {forced:?}");
    }

    #[test]
    fn force_never_dedups_a_collision_with_the_design_task() {
        let plan = ProjectPlan {
            entries: vec![entry("Design task")],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let context = context(&[("task_design", "Design task")]);
        let errors = validate_project_plan_with_options(
            &plan,
            &context,
            DEFAULT_MAX_TASKS,
            ProjectPlanValidationOptions {
                force_dedup_existing_titles: true,
                ..Default::default()
            },
        );
        assert!(message(&errors, "entries[0].title").contains("duplicates existing task"));
    }

    #[test]
    fn force_dedup_keeps_existing_prerequisites_in_cycle_detection() {
        let plan = ProjectPlan {
            entries: vec![entry("Foundation")],
            edges: vec![ProposedEdge {
                dependent: "task_p".to_owned(),
                prerequisite: "Foundation".to_owned(),
            }],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let mut context = context(&[("task_p", "Prerequisite"), ("task_f", "Foundation")]);
        context.existing_tasks[1].prerequisite_task_ids = vec!["task_p".to_owned()];
        let errors = validate_project_plan_with_options(
            &plan,
            &context,
            DEFAULT_MAX_TASKS,
            ProjectPlanValidationOptions {
                force_dedup_existing_titles: true,
                ..Default::default()
            },
        );
        assert!(message(&errors, "edges").contains("dependency cycle detected"));
        assert!(!errors.iter().any(|error| error.message.contains("unknown entry")));
    }

    #[test]
    fn duplicate_titles_and_existing_titles_are_rejected_together() {
        let plan = ProjectPlan {
            entries: vec![entry("Same"), entry("Same"), entry("Existing task")],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[("task_existing", "Existing task")]));
        assert!(message(&errors, "entries[1].title").contains("duplicate title"));
        assert!(message(&errors, "entries[2].title").contains("duplicates existing task"));
    }

    #[test]
    fn blank_target_repository_is_rejected_on_its_entry() {
        let mut blank = entry("Blank repository");
        blank.target_repo_remote_url = Some("  ".to_owned());
        let plan = ProjectPlan {
            entries: vec![entry("Inherits"), blank],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries[1].target_repo_remote_url").contains("must not be blank"));
        assert!(!fields(&errors).contains(&"entries[0].target_repo_remote_url"));
    }

    #[test]
    fn empty_entry_list_is_rejected() {
        let plan = ProjectPlan {
            entries: vec![],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries").contains("at least one"));
    }

    #[test]
    fn too_many_entries_uses_planner_maximum() {
        let plan = ProjectPlan {
            entries: (0..=DEFAULT_MAX_TASKS)
                .map(|index| entry(&format!("Entry {index}")))
                .collect(),
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries").contains("planner maximum is 30"));
    }

    #[test]
    fn mechanical_refactor_plan_uses_bypass_from_description() {
        let mut moved = entry("Extract handlers");
        moved.estimated_changed_files = 60;
        moved.description = "Move handlers without behaviour changes.\n- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into their own crate`".to_owned();
        let mut plan = ProjectPlan {
            entries: vec![moved],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One mechanical extraction.".to_owned(),
        };
        assert!(validate_project_plan(&plan, &context(&[])).is_empty());
        plan.entries[0].description = "No recorded bypass.".to_owned();
        assert!(message(&validate_project_plan(&plan, &context(&[])), "entries[0]").contains("exceeds limit"));
    }

    fn description_prose_plan(description: &str, files: usize) -> ProjectPlan {
        let mut item = entry("Extract handlers");
        item.estimated_changed_files = files;
        item.description = description.to_owned();
        ProjectPlan {
            entries: vec![item],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        }
    }

    #[test]
    fn description_fence_and_footprint_prose_do_not_change_outcome() {
        let bypass = "- `BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into their own crate`";
        for description in [
            "Closed fence:\n```\nMajor deliverables:\n1. Fake\nEstimated size: ~9 files / ~100 changed lines\n```\nImplement the unit.",
            "Unclosed fence:\n```\nEstimated size: ~9 files / ~100 changed lines\nImplement the unit.",
            "Major deliverables: mentioned in prose.\nEstimated size: mentioned in prose.\nImplement the unit.",
        ] {
            let under = description_prose_plan(description, 1);
            assert!(validate_project_plan(&under, &context(&[])).is_empty(), "{description}");
            let over = description_prose_plan(description, 60);
            assert!(
                message(&validate_project_plan(&over, &context(&[])), "entries[0]").contains("exceeds limit"),
                "{description}"
            );
            let allowed = description_prose_plan(&format!("{description}\n{bypass}"), 60);
            assert!(
                validate_project_plan(&allowed, &context(&[])).is_empty(),
                "{description}"
            );
        }
    }

    #[test]
    fn major_deliverables_and_size_limits_reuse_footprint_rules() {
        let mut too_many_deliverables = entry("Large");
        too_many_deliverables.deliverables = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        let plan = ProjectPlan {
            entries: vec![too_many_deliverables],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries[0]").contains("major deliverables exceeds limit of 3"));

        let mut too_many_files = entry("Wide");
        too_many_files.estimated_changed_files = 41;
        let plan = ProjectPlan {
            entries: vec![too_many_files],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries[0]").contains("exceeds limit of 40 files"));

        let mut too_many_lines = entry("Long");
        too_many_lines.estimated_changed_lines = 1_501;
        let plan = ProjectPlan {
            entries: vec![too_many_lines],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries[0]").contains("exceeds limit"));
    }

    #[test]
    fn missing_size_estimates_are_rejected() {
        let mut entry = entry("No estimate");
        entry.estimated_changed_files = 0;
        let plan = ProjectPlan {
            entries: vec![entry],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries[0]").contains("positive integers"));
        assert!(!message(&errors, "entries[0]").contains("missing Estimated size"));
        assert!(!message(&errors, "entries[0]").contains("file list covers"));
    }

    #[test]
    fn unknown_edges_self_edges_and_cycles_are_reported() {
        let mut plan = ProjectPlan {
            entries: vec![entry("A"), entry("B")],
            edges: vec![
                ProposedEdge {
                    dependent: "A".to_owned(),
                    prerequisite: "ghost".to_owned(),
                },
                ProposedEdge {
                    dependent: "A".to_owned(),
                    prerequisite: "A".to_owned(),
                },
                ProposedEdge {
                    dependent: "A".to_owned(),
                    prerequisite: "B".to_owned(),
                },
                ProposedEdge {
                    dependent: "B".to_owned(),
                    prerequisite: "A".to_owned(),
                },
            ],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(fields(&errors).contains(&"edges[0].prerequisite"));
        assert!(message(&errors, "edges[1]").contains("self-edge"));
        assert!(message(&errors, "edges").contains("dependency cycle"));

        plan.edges = vec![ProposedEdge {
            dependent: "A".to_owned(),
            prerequisite: "B".to_owned(),
        }];
        assert!(validate_project_plan(&plan, &context(&[])).is_empty());
    }

    #[test]
    fn cycles_through_existing_task_edges_are_rejected() {
        let plan = ProjectPlan {
            entries: vec![entry("A")],
            edges: vec![
                ProposedEdge {
                    dependent: "A".to_owned(),
                    prerequisite: "task_e".to_owned(),
                },
                ProposedEdge {
                    dependent: "task_f".to_owned(),
                    prerequisite: "A".to_owned(),
                },
            ],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let mut context = context(&[("task_e", "Existing E"), ("task_f", "Existing F")]);
        context.existing_tasks[0].prerequisite_task_ids = vec!["task_f".to_owned()];
        let errors = validate_project_plan(&plan, &context);
        assert!(message(&errors, "edges").contains("dependency cycle detected"));
    }

    #[test]
    fn handle_edges_resolve_by_alias() {
        let mut a = entry("A");
        a.handle = Some("storage".to_owned());
        let b = entry("B");
        let plan = ProjectPlan {
            entries: vec![a, b],
            edges: vec![ProposedEdge {
                dependent: "B".to_owned(),
                prerequisite: "storage".to_owned(),
            }],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        assert!(validate_project_plan(&plan, &context(&[])).is_empty());
    }
    #[test]
    fn simultaneous_footprint_errors_are_reported_in_one_submission() {
        let mut invalid = entry("Wide");
        invalid.deliverables = vec!["a".into(), "b".into(), "c".into(), "d".into()];
        invalid.likely_changed_files = vec!["src/*".into()];
        invalid.estimated_changed_files = 41;
        invalid.estimated_changed_lines = 1_501;
        let plan = ProjectPlan {
            entries: vec![invalid],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One unit.".into(),
        };
        let messages = validate_project_plan(&plan, &context(&[]))
            .iter()
            .map(|e| e.message.clone())
            .collect::<Vec<_>>()
            .join("; ");
        for expected in ["major deliverables", "file glob", "40 files", "1500 changed lines"] {
            assert!(messages.contains(expected), "missing {expected}: {messages}");
        }
    }

    #[test]
    fn generated_lockfile_deletions_render_and_validate() {
        let mut deletion = entry("Delete obsolete lockfile");
        deletion.likely_changed_files = vec!["Cargo.lock (delete)".into()];
        deletion.generated_deletions = Some(boss_protocol::ProjectPlanGeneratedDeletions {
            lines: 10_000,
            paths: vec!["Cargo.lock".into()],
        });
        let plan = ProjectPlan {
            entries: vec![deletion],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "Remove obsolete generated data.".into(),
        };
        assert!(validate_project_plan(&plan, &context(&[])).is_empty());
        assert!(
            plan.render_markdown()
                .contains("Generated deletions: ~10000 lines (Cargo.lock)")
        );
        assert!(
            plan.render_markdown()
                .contains("Breakdown size: 1 entries (1 in-scope, 0 deferred) — Remove obsolete generated data.")
        );
    }

    fn human_entry(title: &str, step: boss_protocol::ProjectPlanHumanStep) -> ProjectPlanEntry {
        ProjectPlanEntry {
            target_repo_remote_url: None,
            id: None,
            handle: None,
            title: title.to_owned(),
            kind: TaskKind::ProjectTask,
            deliverables: vec![],
            likely_changed_files: vec![],
            estimated_changed_files: 0,
            estimated_changed_lines: 0,
            generated_deletions: None,
            effort: EffortLevel::Small,
            reasoning: "Required manual setup.".to_owned(),
            description: "Checklist of manual steps.".to_owned(),
            ordinal: None,
            deferred: false,
            human_step: Some(step),
        }
    }

    #[test]
    fn human_step_skips_code_footprint_and_allows_bidirectional_edges() {
        let mut early = human_entry(
            "Create Apple app record",
            boss_protocol::ProjectPlanHumanStep {
                action: "Create app record and provisioning profile.".into(),
                why_required: "TestFlight uploads fail without them.".into(),
                why_human: "Requires Apple Developer sign-in.".into(),
                done_when: "Both exist in Apple Developer.".into(),
            },
        );
        early.handle = Some("apple-setup".into());
        early.effort = EffortLevel::Max;

        let mut code = entry("Add release workflow");
        code.handle = Some("workflow".into());

        let mut late = human_entry(
            "Configure Buildkite pipeline",
            boss_protocol::ProjectPlanHumanStep {
                action: "Add four secrets and create pipeline.".into(),
                why_required: "Pipeline cannot run without secrets.".into(),
                why_human: "Requires Buildkite secret access.".into(),
                done_when: "Secrets and pipeline exist.".into(),
            },
        );
        late.handle = Some("bk-setup".into());

        let plan = ProjectPlan {
            entries: vec![early, code, late],
            edges: vec![
                ProposedEdge {
                    dependent: "workflow".into(),
                    prerequisite: "apple-setup".into(),
                },
                ProposedEdge {
                    dependent: "bk-setup".into(),
                    prerequisite: "workflow".into(),
                },
            ],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "Early setup gates workflow; pipeline setup follows workflow.".into(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
    }

    #[test]
    fn human_step_missing_fields_are_rejected_with_the_bar() {
        let mut bad_entry = human_entry(
            "Verify release",
            boss_protocol::ProjectPlanHumanStep {
                action: "   ".into(),
                why_required: String::new(),
                why_human: String::new(),
                done_when: String::new(),
            },
        );
        bad_entry.kind = TaskKind::Investigation;
        let bad = ProjectPlan {
            entries: vec![bad_entry],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "Test missing human_step fields.".into(),
        };

        let errors = validate_project_plan(&bad, &context(&[]));
        assert!(message(&errors, "entries[0].kind").contains("human_driven = true"));
        for field in [
            "entries[0].human_step.action",
            "entries[0].human_step.why_required",
            "entries[0].human_step.why_human",
            "entries[0].human_step.done_when",
        ] {
            let msg = message(&errors, field);
            assert!(
                msg.contains("Never use it for verifying, testing, reviewing"),
                "{field}: {msg}"
            );
            assert!(msg.contains("only a person can do"), "{field}: {msg}");
        }
        // Footprint errors must not fire for human steps.
        assert!(!errors.iter().any(|e| e.message.contains("positive integers")));
        assert!(!errors.iter().any(|e| e.message.contains("likely changed files")));
    }

    #[test]
    fn human_steps_kill_switch_rejects_new_human_entries() {
        let plan = ProjectPlan {
            entries: vec![human_entry(
                "Create app record",
                boss_protocol::ProjectPlanHumanStep {
                    action: "Create app record.".into(),
                    why_required: "Uploads need it.".into(),
                    why_human: "Requires Apple sign-in.".into(),
                    done_when: "The app record exists.".into(),
                },
            )],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One manual setup entry.".into(),
        };
        let errors = validate_project_plan_with_options(
            &plan,
            &context(&[]),
            DEFAULT_MAX_TASKS,
            ProjectPlanValidationOptions {
                human_steps_enabled: false,
                ..Default::default()
            },
        );
        let msg = message(&errors, "entries[0].human_step");
        assert!(msg.contains("project_plan_human_steps"), "{msg}");
        assert!(msg.contains("remove this entry"), "{msg}");
    }

    #[test]
    fn cycle_involving_human_step_is_rejected() {
        let mut setup = human_entry(
            "Manual setup",
            boss_protocol::ProjectPlanHumanStep {
                action: "Create secret.".into(),
                why_required: "Code needs secret.".into(),
                why_human: "Account sign-in required.".into(),
                done_when: "Secret saved.".into(),
            },
        );
        setup.handle = Some("setup".into());
        let mut code = entry("Use secret");
        code.handle = Some("code".into());
        let plan = ProjectPlan {
            entries: vec![setup, code],
            edges: vec![
                ProposedEdge {
                    dependent: "code".into(),
                    prerequisite: "setup".into(),
                },
                ProposedEdge {
                    dependent: "setup".into(),
                    prerequisite: "code".into(),
                },
            ],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "Cycle test.".into(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "edges").contains("dependency cycle detected"));
    }
}
