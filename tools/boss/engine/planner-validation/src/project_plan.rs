//! Validation for design-worker-submitted project plans.
//!
//! This is the one authoritative rule set for `boss propose project-plan`.
//! It intentionally reuses the planner's existing footprint parser and cycle
//! detector rather than maintaining a second copy of those rules.

use std::collections::{HashMap, HashSet};

use boss_protocol::{
    EffortLevel, ProjectPlan, ProjectPlanValidationContext, ProposalFieldError, ProposedEdge, TaskKind,
};

use super::{DEFAULT_MAX_TASKS, detect_cycle, footprint::validate_task_footprint};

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
            if let Some(existing_id) = existing_names.get(title) {
                errors.push(ProposalFieldError::new(
                    format!("entries[{index}].title"),
                    format!("title `{title}` duplicates existing task `{existing_id}` in this project"),
                ));
            }
        }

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

        // Reuse the planner's exact per-entry footprint checks: numbered
        // major deliverables, explicit file list, and the 3 / 25 / 1,500
        // limits with generated-deletion handling.
        if let Err(reasons) = validate_task_footprint(&entry.render_footprint_markdown()) {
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
            if let Some(entry_index) = entry_aliases.get(alias) {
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
    for task in &context.existing_tasks {
        let canonical = format!("existing:{}", task.id);
        display_by_canonical.insert(canonical.clone(), task.name.clone());
        canonical_nodes.push(canonical);
    }
    let known: HashSet<&str> = canonical_nodes.iter().map(String::as_str).collect();
    for task in &context.existing_tasks {
        for prerequisite in &task.prerequisite_task_ids {
            let prerequisite = format!("existing:{prerequisite}");
            if known.contains(prerequisite.as_str()) {
                canonical_edges.push(ProposedEdge {
                    dependent: format!("existing:{}", task.id),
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
            handle: None,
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
        too_many_files.estimated_changed_files = 26;
        let plan = ProjectPlan {
            entries: vec![too_many_files],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Default::default(),
            notes: "One bounded unit per entry.".to_owned(),
        };
        let errors = validate_project_plan(&plan, &context(&[]));
        assert!(message(&errors, "entries[0]").contains("exceeds limit of 25 files"));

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
        invalid.estimated_changed_files = 26;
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
        for expected in ["major deliverables", "file glob", "25 files", "1500 changed lines"] {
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
}
