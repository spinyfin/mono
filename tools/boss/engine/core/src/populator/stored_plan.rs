//! Deterministic consumption of a stored [`boss_protocol::ProjectPlanRecord`]
//! during project auto-populate.
//!
//! When a design worker has submitted a validated project plan via
//! `boss propose project-plan`, the Populator reads that stored plan directly
//! from SQLite instead of fetching the markdown design doc from GitHub and
//! calling the LLM Planner. Re-validation checks the design task's current PR
//! binding, current project graph, and `max_tasks`; a plan submitted for a
//! different PR, a cycle, or an over-cap plan fails loudly rather than
//! silently falling back to LLM document parsing. Changes published to the
//! same PR after submission are not detectable from the URL binding alone.

use std::collections::{HashMap, HashSet};

use boss_engine_planner_validation::{
    ProjectPlanValidationOptions, ValidationResult, footprint::parse_task_footprint,
    validate_project_plan_with_options, validate_with_existing_handles,
};
use boss_protocol::{
    Confidence, PLANNER_OUTCOME_NO_BREAKDOWN, PLANNER_OUTCOME_REJECTED_CYCLE,
    PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN, PLANNER_OUTCOME_REJECTED_STALE_PLAN, PLANNER_OUTCOME_REJECTED_TOO_MANY,
    PlannerOutput, ProjectPlan, ProjectPlanExistingTask, ProjectPlanRecord, ProjectPlanValidationContext, ProposedEdge,
    ProposedMergeOrderHint, ProposedTask,
};

use crate::work::{PlannerRunPatch, WorkDb};

use super::{AttemptPlanParams, DEFAULT_DOC_REF, PlanAttempt, PopulateOutcome};

/// `planner_runs.model` value recorded when the Populator materialises tasks
/// deterministically from a stored `project_plan_proposals` row instead of
/// invoking the LLM Planner.
pub const PLANNER_MODEL_PROJECT_PLAN: &str = "project_plan_proposal";

/// Validate a stored [`ProjectPlanRecord`] against current project state and
/// convert it into a materialisable [`PlannerOutput`] without touching GitHub
/// or the LLM Planner.
pub(super) fn attempt_stored_project_plan(
    db: &WorkDb,
    params: &AttemptPlanParams<'_>,
    record: &ProjectPlanRecord,
    merge_validation_enabled: bool,
) -> anyhow::Result<PlanAttempt> {
    let AttemptPlanParams {
        project_id,
        product_id,
        run_id,
        max_tasks,
        force,
        ..
    } = *params;
    let project = db.get_project(project_id)?;
    let product = db.get_product(product_id)?;
    let plan = &record.plan;

    let doc_ref_summary = build_doc_ref_summary(&project, product.as_ref(), record);
    let input_summary = format!(
        "stored project plan: design_task={}, entries={}, edges={}, hints={}, execution={}, pr_head_sha={}, review_round={}, reviewed_by={}, max_tasks={}",
        record.design_task_id,
        plan.entries.len(),
        plan.edges.len(),
        plan.merge_order_hints.len(),
        record.submitted_execution_id,
        record.pr_head_sha.as_deref().unwrap_or("none"),
        record.review.round,
        record.review.reviewed_by.as_deref().unwrap_or("none"),
        max_tasks,
    );

    if let Some(run_id) = run_id {
        let _ = db.update_planner_run(
            run_id,
            PlannerRunPatch::builder()
                .doc_ref(doc_ref_summary)
                .model(PLANNER_MODEL_PROJECT_PLAN)
                .input_summary(input_summary)
                .build(),
        );
    }

    let (current_pr_url, current_pr_head_sha) = db.project_plan_design_task_pr_binding(&record.design_task_id)?;
    if merge_validation_enabled
        && let Some(record_pr_url) = record.pr_url.as_deref().map(str::trim).filter(|url| !url.is_empty())
        && current_pr_url.as_deref() != Some(record_pr_url)
    {
        return Ok(stale_project_plan_attempt(
            &record.design_task_id,
            record_pr_url,
            current_pr_url.as_deref(),
        ));
    }

    if plan.entries.is_empty() {
        return Ok(PlanAttempt::Terminal {
            outcome: PopulateOutcome::EmptyBreakdown,
            patch: PlannerRunPatch::builder()
                .outcome(PLANNER_OUTCOME_NO_BREAKDOWN)
                .result_summary("stored project plan contains no entries")
                .build(),
            title: "Auto-populate: empty stored project plan",
            body: format!(
                "The stored project plan for this design contains no implementation entries. \
                 No tasks were created. Inspect the stored plan with \
                 `bossctl work project-plan {}` and create the implementation tasks manually \
                 from the merged design.",
                record.design_task_id
            ),
        });
    }

    if plan.entries.len() > max_tasks {
        let count = plan.entries.len();
        return Ok(PlanAttempt::Terminal {
            outcome: PopulateOutcome::RejectedTooMany { count, max: max_tasks },
            patch: PlannerRunPatch::builder()
                .outcome(PLANNER_OUTCOME_REJECTED_TOO_MANY)
                .result_summary(format!("rejected: stored plan has {count} tasks, cap is {max_tasks}"))
                .build(),
            title: "Auto-populate rejected: too many tasks",
            body: format!(
                "The stored project plan has {count} tasks, over the cap of {max_tasks}. The whole \
                 proposal was rejected (nothing is silently truncated) and no tasks were \
                 created. Re-run `boss project plan <project> --cap {count}` (or higher), or \
                 inspect the stored plan with `bossctl work project-plan {}` and create the \
                 implementation tasks manually.",
                record.design_task_id
            ),
        });
    }

    let all_existing_tasks = db.project_plan_existing_tasks(project_id)?;
    if merge_validation_enabled {
        let validation_context = ProjectPlanValidationContext {
            design_task_id: record.design_task_id.clone(),
            pr_url: current_pr_url,
            pr_head_sha: current_pr_head_sha,
            existing_tasks: all_existing_tasks.clone(),
        };

        let violations = validate_project_plan_with_options(
            plan,
            &validation_context,
            max_tasks,
            ProjectPlanValidationOptions {
                force_dedup_existing_titles: force,
            },
        );
        if !violations.is_empty() {
            let reason = violations
                .iter()
                .map(|err| format!("- {}: {}", err.field, err.message))
                .collect::<Vec<_>>()
                .join("\n");
            let is_graph_error = violations.iter().any(|err| {
                err.field.starts_with("edges")
                    || err.field.starts_with("merge_order_hints")
                    || err.message.contains("edge reference")
                    || err.message.contains("dependency cycle")
            });
            if is_graph_error {
                return Ok(stored_plan_bad_graph_attempt(&record.design_task_id, reason));
            }
            return Ok(stored_plan_bad_breakdown_attempt(&record.design_task_id, reason));
        }
    }

    let output = project_plan_to_planner_output(plan, &all_existing_tasks);

    if let Some(run_id) = run_id {
        let raw_output = serde_json::to_string(&output).unwrap_or_else(|e| format!("<unserializable: {e}>"));
        let _ = db.update_planner_run(
            run_id,
            PlannerRunPatch::builder()
                .raw_output(raw_output)
                .notes(output.notes.clone())
                .effort_audit(output.effort_audit.join("\n"))
                .build(),
        );
    }

    if !merge_validation_enabled {
        let existing_ids: HashSet<&str> = all_existing_tasks
            .iter()
            .map(|task| task.id.trim())
            .filter(|id| !id.is_empty())
            .collect();
        match validate_with_existing_handles(&output, &existing_ids, max_tasks) {
            ValidationResult::Valid { low_confidence } => {
                return Ok(PlanAttempt::Valid { low_confidence, output });
            }
            ValidationResult::RejectedDuplicateHandle { handle } => {
                return Ok(stored_plan_bad_graph_attempt(
                    &record.design_task_id,
                    format!("duplicate task handle `{handle}`"),
                ));
            }
            ValidationResult::RejectedUnknownHandle { handle } => {
                return Ok(stored_plan_bad_graph_attempt(
                    &record.design_task_id,
                    format!("edge or hint references unknown handle `{handle}`"),
                ));
            }
            ValidationResult::RejectedCycle { cycle } => {
                return Ok(stored_plan_bad_graph_attempt(
                    &record.design_task_id,
                    format!("dependency cycle: {}", cycle.join(" -> ")),
                ));
            }
            ValidationResult::NoBreakdown | ValidationResult::EmptyBreakdown => {
                return Ok(PlanAttempt::Terminal {
                    outcome: PopulateOutcome::EmptyBreakdown,
                    patch: PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_NO_BREAKDOWN)
                        .result_summary("stored project plan contains no entries")
                        .build(),
                    title: "Auto-populate: empty stored project plan",
                    body: format!(
                        "The stored project plan for this design contains no implementation entries. \
                         No tasks were created. Inspect the stored plan with \
                         `bossctl work project-plan {}` and create the implementation tasks manually \
                         from the merged design.",
                        record.design_task_id
                    ),
                });
            }
            ValidationResult::RejectedTooMany { count, max } => {
                return Ok(PlanAttempt::Terminal {
                    outcome: PopulateOutcome::RejectedTooMany { count, max },
                    patch: PlannerRunPatch::builder()
                        .outcome(PLANNER_OUTCOME_REJECTED_TOO_MANY)
                        .result_summary(format!("rejected: stored plan has {count} tasks, cap is {max}"))
                        .build(),
                    title: "Auto-populate rejected: too many tasks",
                    body: format!(
                        "The stored project plan has {count} tasks, over the cap of {max}. The whole \
                         proposal was rejected (nothing is silently truncated) and no tasks were \
                         created. Re-run `boss project plan <project> --cap {count}` (or higher), or \
                         inspect the stored plan with `bossctl work project-plan {}` and create the \
                         implementation tasks manually.",
                        record.design_task_id
                    ),
                });
            }
        }
    }

    Ok(PlanAttempt::Valid {
        low_confidence: output.confidence == Confidence::Low,
        output,
    })
}

fn build_doc_ref_summary(
    project: &boss_protocol::Project,
    product: Option<&boss_protocol::Product>,
    record: &ProjectPlanRecord,
) -> String {
    if let Some(doc_path) = project.design_doc_path.as_deref()
        && let Some(repo_remote_url) = project
            .design_doc_repo_remote_url
            .as_deref()
            .or_else(|| product.and_then(|p| p.repo_remote_url.as_deref()))
    {
        let git_ref = project.design_doc_branch.as_deref().unwrap_or(DEFAULT_DOC_REF);
        return format!("{repo_remote_url}|{git_ref}|{doc_path}");
    }
    record
        .pr_url
        .clone()
        .unwrap_or_else(|| format!("project_plan:{}", record.design_task_id))
}

fn stale_project_plan_attempt(
    design_task_id: &str,
    recorded_pr_url: &str,
    current_pr_url: Option<&str>,
) -> PlanAttempt {
    let current = current_pr_url.unwrap_or("no pull request");
    tracing::warn!(
        recorded_pr_url,
        current_pr_url = current,
        "populator: rejected stored project plan submitted for a different design PR"
    );
    PlanAttempt::Terminal {
        outcome: PopulateOutcome::RejectedStalePlan,
        patch: PlannerRunPatch::builder()
            .outcome(PLANNER_OUTCOME_REJECTED_STALE_PLAN)
            .result_summary(format!(
                "rejected: stored plan PR {recorded_pr_url} does not match design task PR {current}"
            ))
            .build(),
        title: "Auto-populate rejected: stale stored project plan",
        body: format!(
            "The stored project plan was submitted for design PR {recorded_pr_url}, but the design \
             task is now bound to {current}. No tasks were created. Inspect the stored plan with \
             `bossctl work project-plan {design_task_id}` and create the implementation tasks \
             manually from the merged design (or disable the `stored_plan_merge_validation` feature \
             flag and re-run `boss project plan <project>` if the stored plan is still accurate)."
        ),
    }
}

fn stored_plan_bad_breakdown_attempt(design_task_id: &str, reason: String) -> PlanAttempt {
    tracing::warn!(reason, "populator: rejected invalid stored project plan");
    PlanAttempt::Terminal {
        outcome: PopulateOutcome::RejectedInvalidBreakdown { reason: reason.clone() },
        patch: PlannerRunPatch::builder()
            .outcome(PLANNER_OUTCOME_REJECTED_INVALID_BREAKDOWN)
            .result_summary(format!("rejected: {reason}"))
            .build(),
        title: "Auto-populate rejected: invalid stored project plan",
        body: format!(
            "The stored project plan failed validation and no tasks were created:\n{reason}\n\n\
             Inspect the stored plan with `bossctl work project-plan {design_task_id}` and create \
             the implementation tasks manually from the merged design (re-running `boss project plan \
             <project>` will re-read the same stored plan unless the `stored_plan_merge_validation` \
             feature flag is disabled)."
        ),
    }
}

fn stored_plan_bad_graph_attempt(design_task_id: &str, reason: String) -> PlanAttempt {
    tracing::warn!(reason, "populator: rejected malformed stored project plan graph");
    PlanAttempt::Terminal {
        outcome: PopulateOutcome::RejectedBadGraph { reason: reason.clone() },
        patch: PlannerRunPatch::builder()
            .outcome(PLANNER_OUTCOME_REJECTED_CYCLE)
            .result_summary(format!("rejected: {reason}"))
            .build(),
        title: "Auto-populate rejected: malformed stored plan graph",
        body: format!(
            "The stored project plan's task graph was rejected as malformed ({reason}). No tasks \
             were created. Inspect the stored plan with `bossctl work project-plan {design_task_id}` \
             and create the implementation tasks manually from the merged design (re-running \
             `boss project plan <project>` will re-read the same stored plan)."
        ),
    }
}

/// Convert a validated [`ProjectPlan`] into a [`PlannerOutput`] whose handles
/// and edge/hint endpoints are canonicalised for [`crate::materializer::Materializer::apply`].
pub(super) fn project_plan_to_planner_output(
    plan: &ProjectPlan,
    existing_tasks: &[ProjectPlanExistingTask],
) -> PlannerOutput {
    let mut alias_to_canonical: HashMap<String, String> = HashMap::new();
    let mut canonical_handles: Vec<String> = Vec::with_capacity(plan.entries.len());

    for entry in &plan.entries {
        let handle = entry
            .handle
            .as_deref()
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| entry.title.trim())
            .to_owned();
        alias_to_canonical.insert(entry.title.trim().to_owned(), handle.clone());
        if let Some(raw_handle) = entry.handle.as_deref().map(str::trim).filter(|h| !h.is_empty()) {
            alias_to_canonical.insert(raw_handle.to_owned(), handle.clone());
        }
        canonical_handles.push(handle);
    }

    for task in existing_tasks {
        let id = task.id.trim();
        if !id.is_empty() {
            alias_to_canonical
                .entry(id.to_owned())
                .or_insert_with(|| task.id.clone());
        }
        let name = task.name.trim();
        if !name.is_empty() {
            alias_to_canonical
                .entry(name.to_owned())
                .or_insert_with(|| task.id.clone());
        }
    }

    let resolve = |endpoint: &str| -> String {
        let trimmed = endpoint.trim();
        alias_to_canonical
            .get(trimmed)
            .cloned()
            .unwrap_or_else(|| trimmed.to_owned())
    };

    let mut tasks = Vec::with_capacity(plan.entries.len());
    let mut effort_audit = Vec::with_capacity(plan.entries.len());

    for (index, (entry, handle)) in plan.entries.iter().zip(canonical_handles).enumerate() {
        let sanitized_reasoning = entry
            .reasoning
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace('"', "'");
        let effort_line = format!(
            "[effort-classification] level=`{}` matched-rule=`project-plan` reasons=\"{sanitized_reasoning}\"",
            entry.effort.as_str()
        );
        effort_audit.push(effort_line.clone());

        let footprint_markdown = entry.render_footprint_markdown();
        let footprint_brief = parse_task_footprint(&footprint_markdown)
            .map(|footprint| footprint.brief())
            .unwrap_or(footprint_markdown);

        let mut description = entry.description.trim().to_owned();
        if !entry.deliverables.is_empty() {
            description.push_str("\n\nMajor deliverables:\n");
            for (deliverable_index, deliverable) in entry.deliverables.iter().enumerate() {
                description.push_str(&format!("{}. {}\n", deliverable_index + 1, deliverable.trim()));
            }
            description = description.trim_end().to_owned();
        }
        description.push_str(&format!(
            "\n\nExpected implementation footprint (from the design):\n{footprint_brief}\n\n{effort_line}"
        ));

        tasks.push(ProposedTask {
            handle,
            name: entry.title.trim().to_owned(),
            description,
            kind: entry.kind.clone(),
            effort: entry.effort,
            ordinal: entry.ordinal.unwrap_or(index as i64),
            deferred: entry.deferred,
        });
    }

    let edges = plan
        .edges
        .iter()
        .map(|edge| ProposedEdge {
            dependent: resolve(&edge.dependent),
            prerequisite: resolve(&edge.prerequisite),
        })
        .collect();

    let merge_order_hints = plan
        .merge_order_hints
        .iter()
        .map(|hint| ProposedMergeOrderHint {
            task_a: resolve(&hint.task_a),
            task_b: resolve(&hint.task_b),
            reason: hint.reason.clone(),
        })
        .collect();

    PlannerOutput {
        tasks,
        edges,
        merge_order_hints,
        confidence: plan.confidence,
        breakdown_found: true,
        notes: plan.notes.clone(),
        effort_audit,
    }
}
