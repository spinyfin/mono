//! Planner contract types shared between `boss-engine` callers and tests.
//!
//! The Planner is a reusable LLM mini-coordinator:
//! `Planner::plan(PlannerInput) -> Result<PlannerOutput>`. These types define
//! the typed contract so every caller speaks the same shape.
//!
//! See `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`
//! for the full design.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{EffortLevel, TaskKind};

// ---------------------------------------------------------------------------
// Input types
// ---------------------------------------------------------------------------

/// Provenance record for the design doc fetched by the Planner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DocRef {
    /// Canonical remote URL of the repository the doc lives in.
    pub repo_remote_url: String,
    /// The branch name or commit SHA at which the doc was fetched.
    pub git_ref: String,
    /// Repo-relative path to the design doc, e.g. `tools/boss/docs/designs/foo.md`.
    pub path: String,
}

/// Slim project view supplied to the Planner as context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectContext {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub description: String,
    pub goal: String,
}

/// Slim product view supplied to the Planner as context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProductContext {
    pub id: String,
    pub slug: String,
    pub name: String,
    pub repo_remote_url: String,
}

/// Minimal task record passed to the Planner so it can avoid proposing
/// tasks whose names duplicate ones already in the project.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskBrief {
    pub id: String,
    pub name: String,
}

/// All inputs the Planner needs to produce a task-graph proposal.
#[derive(bon::Builder, Debug, Clone, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct PlannerInput {
    /// Full text of the merged design doc fetched live from GitHub.
    pub design_doc: String,
    /// Provenance record so the audit trail can reproduce the fetch.
    pub design_doc_ref: DocRef,
    /// Project the tasks will be created in.
    pub project: ProjectContext,
    /// Product the project belongs to.
    pub product: ProductContext,
    /// Tasks already in the project — a dedup hint for the Planner.
    pub existing_tasks: Vec<TaskBrief>,
    /// Hard cap surfaced to the model; proposals exceeding it are rejected.
    pub max_tasks: usize,
}

// ---------------------------------------------------------------------------
// Output types
// ---------------------------------------------------------------------------

/// The Planner's confidence in the task-graph it extracted.
///
/// `Low` does not block materialization — tasks are always staged with
/// `autostart = false` and require operator release regardless — but it
/// escalates the attention-item prominence so the operator knows to
/// scrutinize the plan before releasing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    #[default]
    Medium,
    Low,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::High => "high",
            Confidence::Medium => "medium",
            Confidence::Low => "low",
        }
    }
}

// ---------------------------------------------------------------------------
// Worker-submitted project plans
// ---------------------------------------------------------------------------

/// One implementation entry with its declared footprint and rationale.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanEntry {
    /// Optional proposal-local edge identifier. Edges may use this or `title`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(alias = "name")]
    pub title: String,
    pub kind: TaskKind,
    pub deliverables: Vec<String>,
    pub likely_changed_files: Vec<String>,
    #[serde(alias = "estimated_files")]
    pub estimated_changed_files: usize,
    #[serde(alias = "estimated_lines")]
    pub estimated_changed_lines: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generated_deletions: Option<ProjectPlanGeneratedDeletions>,
    pub effort: EffortLevel,
    pub reasoning: String,
    pub description: String,
    /// Soft ordering hint. The entry list order is authoritative when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<i64>,
    /// Future / not-a-v1-blocker entry. Mirrors [`ProposedTask::deferred`].
    #[serde(default)]
    #[builder(default)]
    pub deferred: bool,
}

/// Whole-file generated lockfile deletions, excluded from the changed-line estimate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanGeneratedDeletions {
    pub lines: usize,
    pub paths: Vec<String>,
}

impl ProjectPlanEntry {
    /// The footprint block accepted by the existing deterministic footprint
    /// parser. Keeping this rendering shared with [`ProjectPlan::render_markdown`]
    /// is what lets validation reuse the planner's per-entry checks instead of
    /// maintaining a second, subtly different rule set.
    pub fn render_footprint_markdown(&self) -> String {
        let mut out = String::from("Major deliverables:\n\n");
        for (index, deliverable) in self.deliverables.iter().enumerate() {
            out.push_str(&format!("{}. {}\n", index + 1, deliverable.trim()));
        }
        out.push_str("\nLikely changed files:\n\n");
        for path in &self.likely_changed_files {
            out.push_str(&format!("- {}\n", render_file_entry(path)));
        }
        out.push_str(&format!(
            "\nEstimated size: ~{} files / ~{} changed lines",
            self.estimated_changed_files, self.estimated_changed_lines
        ));
        if let Some(generated) = &self.generated_deletions {
            out.push_str(&format!(
                "\nGenerated deletions: ~{} lines ({})",
                generated.lines,
                generated.paths.join(", ")
            ));
        }
        out
    }

    pub fn edge_aliases(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.title.trim()).chain(self.handle.as_deref().map(str::trim))
    }
}

/// Format one likely-changed-files entry for the shared footprint parser.
/// Plain paths become backtick-wrapped; an existing glob annotation
/// (` (~N files)`) is preserved outside the backticks.
fn render_file_entry(raw: &str) -> String {
    let raw = raw.trim();
    if raw.starts_with('`') {
        return raw.to_owned();
    }
    if let Some((path, annotation)) = raw.split_once(" (") {
        return format!("`{path}` ({annotation}");
    }
    format!("`{raw}`")
}

/// A validated implementation proposal stored for a project design.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPlan {
    pub entries: Vec<ProjectPlanEntry>,
    #[serde(default)]
    #[serde(deserialize_with = "strict_plan_edges")]
    pub edges: Vec<ProposedEdge>,
    #[serde(default)]
    #[serde(deserialize_with = "strict_plan_hints")]
    pub merge_order_hints: Vec<ProposedMergeOrderHint>,
    #[serde(default)]
    pub confidence: Confidence,
    #[serde(default)]
    pub notes: String,
}

fn strict_plan_edges<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ProposedEdge>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Edge {
        dependent: String,
        prerequisite: String,
    }
    Ok(Vec::<Edge>::deserialize(d)?
        .into_iter()
        .map(|e| ProposedEdge {
            dependent: e.dependent,
            prerequisite: e.prerequisite,
        })
        .collect())
}

fn strict_plan_hints<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ProposedMergeOrderHint>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Hint {
        task_a: String,
        task_b: String,
        reason: String,
    }
    Ok(Vec::<Hint>::deserialize(d)?
        .into_iter()
        .map(|h| ProposedMergeOrderHint {
            task_a: h.task_a,
            task_b: h.task_b,
            reason: h.reason,
        })
        .collect())
}

impl ProjectPlan {
    /// Render the human-readable task breakdown for a design doc.
    ///
    /// The output is deterministic and derives every task boundary,
    /// dependency, deliverable, file estimate, and effort value from this
    /// same JSON, so the doc and the stored plan cannot drift.
    pub fn render_markdown(&self) -> String {
        let mut out = String::from("## Proposed implementation task breakdown\n\n");
        out.push_str(&format!(
            "Breakdown size: {} entries ({} in-scope, {} deferred) — {}\n\n",
            self.entries.len(),
            self.entries.iter().filter(|entry| !entry.deferred).count(),
            self.entries.iter().filter(|entry| entry.deferred).count(),
            self.notes.split_whitespace().collect::<Vec<_>>().join(" ")
        ));
        for entry in &self.entries {
            out.push_str(&format!("### {}\n\n", entry.title.trim()));
            if !entry.description.trim().is_empty() {
                out.push_str(entry.description.trim());
                out.push_str("\n\n");
            }
            out.push_str(&format!("Task kind: {}\n\n", entry.kind));
            out.push_str(&entry.render_footprint_markdown());
            out.push_str("\n\n");
            out.push_str(&format!("Reasoning: {}\n", entry.reasoning.trim()));
            out.push_str(if entry.deferred {
                "Scope: deferred (future / not a v1 blocker)\n"
            } else {
                "Scope: in-scope\n"
            });
            out.push_str(&format!("Effort: {}\n", entry.effort));
            let dependencies = self.dependency_titles_for(entry);
            if dependencies.is_empty() {
                out.push_str("Dependencies: none\n");
            } else {
                out.push_str(&format!("Dependencies: {}\n", dependencies.join(", ")));
            }
            out.push('\n');
        }
        let existing_edges: Vec<&ProposedEdge> = self
            .edges
            .iter()
            .filter(|edge| {
                !self
                    .entries
                    .iter()
                    .any(|entry| entry.edge_aliases().any(|alias| alias == edge.dependent.trim()))
            })
            .collect();
        if !existing_edges.is_empty() {
            out.push_str("Dependencies involving existing tasks:\n\n");
            for edge in existing_edges {
                out.push_str(&format!(
                    "- {} depends on {}\n",
                    self.entry_display_name(&edge.dependent),
                    self.entry_display_name(&edge.prerequisite)
                ));
            }
            out.push('\n');
        }
        if !self.merge_order_hints.is_empty() {
            out.push_str("Non-blocking merge-order hints:\n\n");
            for hint in &self.merge_order_hints {
                out.push_str(&format!(
                    "- {} / {}: {}\n",
                    self.entry_display_name(&hint.task_a),
                    self.entry_display_name(&hint.task_b),
                    hint.reason.trim()
                ));
            }
        }
        out.trim_end().to_owned()
    }

    fn entry_display_name(&self, endpoint: &str) -> String {
        let endpoint = endpoint.trim();
        self.entries
            .iter()
            .find(|entry| entry.edge_aliases().any(|alias| alias == endpoint))
            .map(|entry| entry.title.trim().to_owned())
            .unwrap_or_else(|| endpoint.to_owned())
    }

    fn dependency_titles_for(&self, entry: &ProjectPlanEntry) -> Vec<String> {
        let mut titles: Vec<String> = self
            .edges
            .iter()
            .filter(|edge| entry.edge_aliases().any(|alias| alias == edge.dependent.trim()))
            .map(|edge| self.entry_display_name(&edge.prerequisite))
            .collect();
        titles.sort();
        titles.dedup();
        titles
    }

    /// Deterministically convert this validated, approved project plan into the
    /// [`PlannerOutput`] consumed by the Materializer.
    ///
    /// Performs no inference, rewriting, or splitting: every entry becomes one
    /// [`ProposedTask`] with its declared effort, kind, deferred flag, and
    /// footprint, and edges/hints resolve through each entry's declared handle
    /// or title (and any referenced existing project tasks).
    pub fn to_planner_output(&self, existing_tasks: &[TaskBrief]) -> PlannerOutput {
        use std::collections::{HashMap, HashSet};

        let mut alias_to_handle: HashMap<String, String> = HashMap::new();
        let mut tasks: Vec<ProposedTask> = Vec::with_capacity(self.entries.len());
        let mut effort_audit: Vec<String> = Vec::with_capacity(self.entries.len());

        for (index, entry) in self.entries.iter().enumerate() {
            let handle = entry
                .handle
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| entry.title.trim())
                .to_owned();
            for alias in entry.edge_aliases() {
                if !alias.is_empty() {
                    alias_to_handle.insert(alias.to_owned(), handle.clone());
                }
            }
            let description = format!(
                "{}\n\n{}\n\nReasoning: {}",
                entry.description.trim(),
                entry.render_footprint_markdown(),
                entry.reasoning.trim(),
            );
            effort_audit.push(format!(
                "{}: {} ({})",
                entry.title.trim(),
                entry.effort,
                entry.reasoning.trim()
            ));
            tasks.push(ProposedTask {
                handle,
                name: entry.title.trim().to_owned(),
                description,
                kind: entry.kind.clone(),
                effort: entry.effort,
                ordinal: entry.ordinal.unwrap_or((index + 1) as i64),
                deferred: entry.deferred,
            });
        }

        // If an edge or hint references an existing project task (by id or
        // name), include a dedup anchor so validation and Materializer::apply
        // resolve the handle to that existing task without creating a duplicate.
        let mut existing_by_alias: HashMap<&str, &TaskBrief> = HashMap::new();
        for existing in existing_tasks {
            existing_by_alias.insert(existing.id.trim(), existing);
            existing_by_alias.insert(existing.name.trim(), existing);
        }
        let mut added_existing: HashSet<String> = HashSet::new();
        let mut resolve_endpoint = |raw: &str, tasks: &mut Vec<ProposedTask>| -> String {
            let trimmed = raw.trim();
            if let Some(handle) = alias_to_handle.get(trimmed) {
                return handle.clone();
            }
            if let Some(existing) = existing_by_alias.get(trimmed) {
                if added_existing.insert(existing.id.clone()) {
                    tasks.push(ProposedTask {
                        handle: existing.id.clone(),
                        name: existing.name.clone(),
                        description: String::new(),
                        kind: TaskKind::ProjectTask,
                        effort: EffortLevel::Small,
                        ordinal: 0,
                        deferred: false,
                    });
                }
                return existing.id.clone();
            }
            trimmed.to_owned()
        };

        let edges = self
            .edges
            .iter()
            .map(|edge| ProposedEdge {
                dependent: resolve_endpoint(&edge.dependent, &mut tasks),
                prerequisite: resolve_endpoint(&edge.prerequisite, &mut tasks),
            })
            .collect();
        let merge_order_hints = self
            .merge_order_hints
            .iter()
            .map(|hint| ProposedMergeOrderHint {
                task_a: resolve_endpoint(&hint.task_a, &mut tasks),
                task_b: resolve_endpoint(&hint.task_b, &mut tasks),
                reason: hint.reason.clone(),
            })
            .collect();

        PlannerOutput {
            tasks,
            edges,
            merge_order_hints,
            confidence: self.confidence,
            breakdown_found: true,
            effort_audit,
            notes: self.notes.clone(),
        }
    }
}

/// Maximum number of background-coordinator editorial review rounds for a
/// design task's project plan before escalating to the owner as a decision.
pub const DEFAULT_MAX_PROJECT_PLAN_REVIEW_ROUNDS: u32 = 3;

/// Lifecycle state of the background coordinator's editorial review for a
/// stored project plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectPlanReviewStatus {
    #[default]
    Pending,
    Approved,
    ChangesRequested,
    Escalated,
}

impl ProjectPlanReviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::ChangesRequested => "changes_requested",
            Self::Escalated => "escalated",
        }
    }
}

impl std::fmt::Display for ProjectPlanReviewStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProjectPlanReviewStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "changes_requested" => Ok(Self::ChangesRequested),
            "escalated" => Ok(Self::Escalated),
            other => Err(format!("unknown project plan review status `{other}`")),
        }
    }
}

/// Editorial review verdict recorded by the background coordinator for one
/// submitted project plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectPlanReviewVerdict {
    Approve,
    RequestChanges,
    Escalate,
}

impl ProjectPlanReviewVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::RequestChanges => "request_changes",
            Self::Escalate => "escalate",
        }
    }
}

impl std::fmt::Display for ProjectPlanReviewVerdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ProjectPlanReviewVerdict {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "approve" => Ok(Self::Approve),
            "request_changes" => Ok(Self::RequestChanges),
            "escalate" => Ok(Self::Escalate),
            other => Err(format!("unknown project plan review verdict `{other}`")),
        }
    }
}

/// One completed editorial review round preserved in the stored plan's audit
/// history.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProjectPlanReviewRound {
    pub round: u32,
    pub verdict: ProjectPlanReviewVerdict,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub findings: Vec<String>,
    pub summary: String,
    pub reviewed_at: String,
    pub reviewed_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal_id: Option<String>,
    #[serde(default)]
    #[builder(default)]
    pub escalated: bool,
}

/// Editorial review verdict, findings, and round tracking stored alongside a
/// project plan.
#[derive(bon::Builder, Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProjectPlanEditorialReview {
    #[serde(default)]
    #[builder(default)]
    pub status: ProjectPlanReviewStatus,
    #[serde(default)]
    #[builder(default)]
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ProjectPlanReviewVerdict>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub findings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub escalation_question_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub history: Vec<ProjectPlanReviewRound>,
}

/// A row in `project_plan_proposals`: the latest valid plan for a design task.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProjectPlanRecord {
    pub design_task_id: String,
    pub submitted_execution_id: String,
    pub pr_url: Option<String>,
    pub pr_head_sha: Option<String>,
    pub plan: ProjectPlan,
    #[serde(default)]
    #[builder(default)]
    pub review: ProjectPlanEditorialReview,
    pub created_at: String,
    pub updated_at: String,
}

/// Engine-derived submission envelope persisted in `worker_proposals`.
///
/// Workers submit [`ProjectPlan`] itself. The engine fills the binding fields
/// from the attributed execution and its current PR row, so a worker cannot
/// claim a different design task or PR head.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPlanProposalPayload {
    pub design_task_id: String,
    pub submitted_execution_id: String,
    pub pr_url: Option<String>,
    pub pr_head_sha: Option<String>,
    pub plan: ProjectPlan,
}

/// Existing task identity accepted as an edge endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPlanExistingTask {
    pub id: String,
    pub name: String,
    /// Existing `blocks` prerequisites in the same project. These are part
    /// of the graph when checking that proposed edges do not close a cycle
    /// through work that is already materialised.
    #[serde(default)]
    pub prerequisite_task_ids: Vec<String>,
}

/// Engine-derived context used by the shared project-plan validator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPlanValidationContext {
    pub design_task_id: String,
    pub pr_url: Option<String>,
    pub pr_head_sha: Option<String>,
    pub existing_tasks: Vec<ProjectPlanExistingTask>,
}

impl std::fmt::Display for Confidence {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A single task proposed by the Planner.
///
/// `handle` is a proposal-local identifier (e.g. `"schema-migration"`) used
/// to reference this task in [`ProposedEdge`] dependency declarations.  The
/// Materializer resolves handles to real task ids at apply time.
#[derive(bon::Builder, Debug, Clone, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProposedTask {
    /// Proposal-local identifier; referenced by [`ProposedEdge`].
    pub handle: String,
    pub name: String,
    pub description: String,
    /// `project_task` (default) or `investigation`.  The Planner never
    /// emits `design`, `chore`, `revision`, or `task`.
    pub kind: TaskKind,
    /// Effort estimate; the Planner never emits `max` (human-only).
    pub effort: EffortLevel,
    /// Soft ordering hint — not a hard dependency gate (edges are).
    pub ordinal: i64,
    /// When `true`, the Materializer files the row with `tasks.deferred = 1`
    /// so automatic dispatch (including the dependency auto-unblock cascade)
    /// will not mint an execution. Defaults to `false` for back-compat with
    /// proposals that predate this field.
    #[serde(default)]
    #[builder(default)]
    pub deferred: bool,
}

/// A directed dependency edge between two proposed tasks, expressed by handle.
///
/// Semantics: `prerequisite` must land before `dependent` can start.
/// Mirrors the `blocks` relation in `add_dependency`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposedEdge {
    /// Handle of the task that is gated (must wait for the prerequisite).
    pub dependent: String,
    /// Handle of the task that gates it.
    pub prerequisite: String,
}

/// A soft file-overlap hint between two otherwise-parallel proposed tasks,
/// expressed by handle.
///
/// This is deliberately NOT a [`ProposedEdge`]: it never gates dispatch — both
/// `task_a` and `task_b` remain independently startable, exactly like the
/// design's "merge_order is non-blocking by construction" (see the
/// merge-conflict-reduction design, "Composition with T2253's P5-lite"). It
/// exists only so a later merge-time consumer can order the two PRs and stamp
/// the later one with a preservation obligation. The Planner emits this only
/// when two tasks it has otherwise declared parallel are clearly and
/// substantially likely to co-edit the same file(s) — never for incidental
/// overlap.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProposedMergeOrderHint {
    /// Handle of one of the two overlapping tasks.
    pub task_a: String,
    /// Handle of the other overlapping task.
    pub task_b: String,
    /// Free-text rationale: which file(s)/surface the two tasks are expected
    /// to co-edit.
    pub reason: String,
}

/// The Planner's structured output — a validated, typed task-graph proposal.
///
/// This is the shape the engine deserialises directly from the Anthropic
/// structured-output call.  A JSON Schema for this type is exported by
/// [`planner_output_schema`] for use as the forced tool-call `input_schema`.
#[derive(bon::Builder, Debug, Clone, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct PlannerOutput {
    pub tasks: Vec<ProposedTask>,
    /// Dependency edges between tasks, referenced by handle.
    pub edges: Vec<ProposedEdge>,
    /// Soft file-overlap hints between otherwise-parallel tasks, referenced
    /// by handle. Never gates dispatch — see [`ProposedMergeOrderHint`].
    /// `#[serde(default)]` so a proposal from before this field existed still
    /// deserialises.
    #[serde(default)]
    #[builder(default)]
    pub merge_order_hints: Vec<ProposedMergeOrderHint>,
    pub confidence: Confidence,
    /// `false` when the design doc contained no task-breakdown section at
    /// all — a clean no-op signal, distinct from "found a breakdown but it
    /// was empty".
    pub breakdown_found: bool,
    /// Free-text rationale from the Planner, persisted in `planner_runs` for
    /// the operator to inspect after the fact.
    pub notes: String,
    /// One `[effort-classification] …` line per proposed task, in the same
    /// format the coordinator and engine emit today.
    ///
    /// This field is **derived** by `Planner` (`tools/boss/engine/core/src/
    /// planner.rs::derive_effort_audit`) from each task's `description`,
    /// which already ends with the identical line — the model is no longer
    /// asked to emit `effort_audit` at all (see `planner_output_schema`,
    /// which omits it from both `required` and `properties`), so there is no
    /// model-controlled shape to guard against here. `PlannerOutput` is a
    /// bidirectional wire type (also carried in
    /// `FrontendEvent::PlanProjectResult` and re-decoded/re-emitted by the
    /// CLI), so this field deserialises normally like every other field —
    /// only `planner_output_from_response` neutralises the raw JSON key
    /// before deserialising the model's tool-call input, confining any
    /// tolerance for a malformed model shape to that one call site instead of
    /// making the type lossy for every other caller.
    #[serde(default)]
    #[builder(default)]
    pub effort_audit: Vec<String>,
}

// ---------------------------------------------------------------------------
// Apply result
// ---------------------------------------------------------------------------

/// Result returned by `Materializer::apply` after a successful (or partially
/// deduped) application of a [`PlannerOutput`] proposal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplyResult {
    /// IDs of tasks created in this run (already existed rows are in `skipped`).
    pub created: Vec<String>,
    /// Names of tasks that were skipped because a non-deleted task with that
    /// name already existed in the project.
    pub skipped: Vec<String>,
    /// Number of `blocks` dependency edges inserted.
    pub edges_created: usize,
    /// Number of non-blocking `merge_order` edges inserted from the proposal's
    /// `merge_order_hints` (soft file-overlap pairings; never gate dispatch).
    /// `#[serde(default)]` so an [`ApplyResult`] serialized before this field
    /// existed still deserialises.
    #[serde(default)]
    pub merge_order_edges_created: usize,
}

// ---------------------------------------------------------------------------
// JSON Schema for structured-output enforcement
// ---------------------------------------------------------------------------

/// Returns the JSON Schema used as the `input_schema` of the Anthropic forced
/// tool-call that constrains the Planner's response to [`PlannerOutput`].
///
/// The schema is intentionally conservative: it marks every field `required`
/// and enumerates the legal values for all enum fields, so a deserialization
/// failure means the model returned something outside the contract rather than
/// a missing optional.
pub fn planner_output_schema() -> Value {
    json!({
        "type": "object",
        "required": [
            "tasks",
            "edges",
            "merge_order_hints",
            "confidence",
            "breakdown_found",
            "notes"
        ],
        "additionalProperties": false,
        "properties": {
            "tasks": {
                "type": "array",
                "description": "Proposed implementation tasks extracted from the design doc.",
                "items": {
                    "type": "object",
                    "required": ["handle", "name", "description", "kind", "effort", "ordinal", "deferred"],
                    "additionalProperties": false,
                    "properties": {
                        "handle": {
                            "type": "string",
                            "description": "Proposal-local identifier for this task, referenced in edges."
                        },
                        "name": {
                            "type": "string",
                            "description": "Short task name as it will appear in Boss."
                        },
                        "description": {
                            "type": "string",
                            "description": "Full task description, including the [effort-classification] audit line."
                        },
                        "kind": {
                            "type": "string",
                            "enum": ["project_task", "investigation"],
                            "description": "Task kind. Use project_task by default; investigation for research/audit/diagnose tasks."
                        },
                        "effort": {
                            "type": "string",
                            "enum": ["trivial", "small", "medium", "large"],
                            "description": "Effort estimate. Never use max (human-only)."
                        },
                        "ordinal": {
                            "type": "integer",
                            "description": "Soft ordering hint; not a hard dependency gate."
                        },
                        "deferred": {
                            "type": "boolean",
                            "description": "True when this task is future / not a v1 blocker. Files tasks.deferred so automatic dispatch (including the dependency cascade) will not mint an execution until an operator explicitly approves it."
                        }
                    }
                }
            },
            "edges": {
                "type": "array",
                "description": "Dependency edges between proposed tasks, by handle.",
                "items": {
                    "type": "object",
                    "required": ["dependent", "prerequisite"],
                    "additionalProperties": false,
                    "properties": {
                        "dependent": {
                            "type": "string",
                            "description": "Handle of the task that is gated (must wait)."
                        },
                        "prerequisite": {
                            "type": "string",
                            "description": "Handle of the task that gates it (must land first)."
                        }
                    }
                }
            },
            "merge_order_hints": {
                "type": "array",
                "description": "Soft file-overlap hints between otherwise-parallel tasks, by handle. Never gates dispatch — use a `blocks` edge for true prerequisites instead.",
                "items": {
                    "type": "object",
                    "required": ["task_a", "task_b", "reason"],
                    "additionalProperties": false,
                    "properties": {
                        "task_a": {
                            "type": "string",
                            "description": "Handle of one of the two overlapping tasks."
                        },
                        "task_b": {
                            "type": "string",
                            "description": "Handle of the other overlapping task."
                        },
                        "reason": {
                            "type": "string",
                            "description": "Which file(s)/surface the two tasks are expected to co-edit."
                        }
                    }
                }
            },
            "confidence": {
                "type": "string",
                "enum": ["high", "medium", "low"],
                "description": "Planner's confidence in the quality of this proposal."
            },
            "breakdown_found": {
                "type": "boolean",
                "description": "true if the doc contained a task-breakdown section; false for a clean no-op."
            },
            "notes": {
                "type": "string",
                "description": "Free-text rationale persisted in planner_runs for operator review."
            }
        }
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_output_schema_is_valid_json() {
        let schema = planner_output_schema();
        // Must serialise without panic and contain required keys.
        let s = serde_json::to_string(&schema).expect("schema serialises");
        assert!(s.contains("\"tasks\""));
        assert!(s.contains("\"edges\""));
        assert!(s.contains("\"confidence\""));
        assert!(s.contains("\"breakdown_found\""));
    }

    #[test]
    fn planner_output_round_trips() {
        let output = PlannerOutput {
            tasks: vec![ProposedTask {
                handle: "schema".into(),
                name: "Add schema".into(),
                description: "Add the schema types.".into(),
                kind: TaskKind::ProjectTask,
                effort: EffortLevel::Small,
                ordinal: 1,
                deferred: false,
            }],
            edges: vec![],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            breakdown_found: true,
            notes: "Clear breakdown found.".into(),
            effort_audit: vec![
                "[effort-classification] level=`small` matched-rule=`rule 1` reasons=\"protocol types\"".into(),
            ],
        };

        let json = serde_json::to_string(&output).expect("serialises");
        let back: PlannerOutput = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(back.tasks.len(), 1);
        assert_eq!(back.tasks[0].handle, "schema");
        assert_eq!(back.confidence, Confidence::High);
        assert!(back.breakdown_found);
        // `effort_audit` is a bidirectional wire field (carried in
        // `FrontendEvent::PlanProjectResult` and re-decoded by the CLI) — it
        // must round-trip faithfully even though the engine, not the model,
        // is the one that populates it.
        assert_eq!(back.effort_audit, output.effort_audit);
    }

    #[test]
    fn apply_result_round_trips() {
        let result = ApplyResult {
            created: vec!["task_abc".into(), "task_def".into()],
            skipped: vec!["Existing task".into()],
            edges_created: 1,
            merge_order_edges_created: 2,
        };

        let json = serde_json::to_string(&result).expect("serialises");
        let back: ApplyResult = serde_json::from_str(&json).expect("deserialises");
        assert_eq!(back.created.len(), 2);
        assert_eq!(back.skipped.len(), 1);
        assert_eq!(back.edges_created, 1);
        assert_eq!(back.merge_order_edges_created, 2);
    }

    /// An `ApplyResult` JSON payload written before `merge_order_edges_created`
    /// existed must still deserialise (the field defaults to 0).
    #[test]
    fn apply_result_deserialises_without_merge_order_field() {
        let legacy = r#"{"created":["task_a"],"skipped":[],"edges_created":3}"#;
        let back: ApplyResult = serde_json::from_str(legacy).expect("legacy payload deserialises");
        assert_eq!(back.edges_created, 3);
        assert_eq!(back.merge_order_edges_created, 0);
    }

    #[test]
    fn confidence_display() {
        assert_eq!(Confidence::High.as_str(), "high");
        assert_eq!(Confidence::Medium.as_str(), "medium");
        assert_eq!(Confidence::Low.as_str(), "low");
        assert_eq!(Confidence::High.to_string(), "high");
    }

    // -----------------------------------------------------------------------
    // Schema-as-contract tests
    //
    // These pin the *observable contract* of `planner_output_schema()` against
    // the types it is meant to enforce, so the hand-maintained JSON Schema
    // cannot silently drift from `PlannerOutput` / `ProposedTask` /
    // `ProposedEdge` (or from the `Confidence` / `TaskKind` / `EffortLevel`
    // enums) and cause runtime deserialization failures. They deliberately
    // derive their expectations from serde and the enum types — not from the
    // `json!` literal — so a change to either side that the other doesn't
    // mirror trips a failure.
    // -----------------------------------------------------------------------

    /// The serde field names of a value, as actually emitted by `Serialize`.
    fn serde_field_names<T: Serialize>(value: &T) -> Vec<String> {
        let mut keys: Vec<String> = serde_json::to_value(value)
            .expect("serialises")
            .as_object()
            .expect("value serialises to a JSON object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    /// Pull a JSON array of strings out of the schema at `pointer`.
    fn string_array(schema: &Value, pointer: &str) -> Vec<String> {
        schema
            .pointer(pointer)
            .unwrap_or_else(|| panic!("schema has no value at {pointer}"))
            .as_array()
            .unwrap_or_else(|| panic!("schema value at {pointer} is not an array"))
            .iter()
            .map(|v| {
                v.as_str()
                    .unwrap_or_else(|| panic!("entry at {pointer} is not a string"))
                    .to_string()
            })
            .collect()
    }

    fn sorted(mut v: Vec<String>) -> Vec<String> {
        v.sort();
        v
    }

    /// A fully-populated sample used to derive the serde field names of every
    /// output type (one task, one edge) without restating them by hand.
    fn sample_output() -> PlannerOutput {
        PlannerOutput {
            tasks: vec![ProposedTask {
                handle: "schema".into(),
                name: "Add schema".into(),
                description: "Add the schema types.".into(),
                kind: TaskKind::ProjectTask,
                effort: EffortLevel::Small,
                ordinal: 1,
                deferred: false,
            }],
            edges: vec![ProposedEdge {
                dependent: "impl".into(),
                prerequisite: "schema".into(),
            }],
            merge_order_hints: vec![ProposedMergeOrderHint {
                task_a: "schema".into(),
                task_b: "impl".into(),
                reason: "both touch the shared config module".into(),
            }],
            confidence: Confidence::High,
            breakdown_found: true,
            notes: "Clear breakdown found.".into(),
            effort_audit: vec!["[effort-classification] level=`small`".into()],
        }
    }

    #[test]
    fn schema_top_level_required_matches_planner_output_fields() {
        let schema = planner_output_schema();
        let required = sorted(string_array(&schema, "/required"));
        // `effort_audit` is deliberately excluded: it is engine-derived (see
        // `derive_effort_audit` in `boss-engine-core`), never emitted by the
        // model, and therefore absent from both the schema's `required` list
        // and its `properties` — it is a wire field, not a model contract
        // field.
        let fields: Vec<String> = serde_field_names(&sample_output())
            .into_iter()
            .filter(|f| f != "effort_audit")
            .collect();
        assert_eq!(
            required, fields,
            "top-level `required` must list exactly PlannerOutput's serde fields, minus the engine-derived `effort_audit`"
        );
    }

    #[test]
    fn schema_task_items_required_matches_proposed_task_fields() {
        let schema = planner_output_schema();
        let sample = sample_output();
        let required = sorted(string_array(&schema, "/properties/tasks/items/required"));
        let fields = serde_field_names(&sample.tasks[0]);
        assert_eq!(
            required, fields,
            "tasks[].items `required` must list exactly ProposedTask's serde fields"
        );
    }

    #[test]
    fn schema_edge_items_required_matches_proposed_edge_fields() {
        let schema = planner_output_schema();
        let sample = sample_output();
        let required = sorted(string_array(&schema, "/properties/edges/items/required"));
        let fields = serde_field_names(&sample.edges[0]);
        assert_eq!(
            required, fields,
            "edges[].items `required` must list exactly ProposedEdge's serde fields"
        );
    }

    #[test]
    fn schema_merge_order_hint_items_required_matches_field_names() {
        let schema = planner_output_schema();
        let sample = sample_output();
        let required = sorted(string_array(&schema, "/properties/merge_order_hints/items/required"));
        let fields = serde_field_names(&sample.merge_order_hints[0]);
        assert_eq!(
            required, fields,
            "merge_order_hints[].items `required` must list exactly ProposedMergeOrderHint's serde fields"
        );
    }

    #[test]
    fn merge_order_hints_defaults_to_empty_when_absent() {
        // Older/hand-written documents without this field must still
        // deserialise (`#[serde(default)]`), so a proposal predating this
        // field is not rejected outright.
        let doc = json!({
            "tasks": [],
            "edges": [],
            "confidence": "high",
            "breakdown_found": false,
            "notes": "",
            "effort_audit": []
        });
        let output: PlannerOutput = serde_json::from_value(doc).expect("missing merge_order_hints defaults to []");
        assert!(output.merge_order_hints.is_empty());
    }

    #[test]
    fn schema_confidence_enum_matches_confidence_variants() {
        let schema = planner_output_schema();
        let enum_vals = string_array(&schema, "/properties/confidence/enum");
        let expected: Vec<String> = [Confidence::High, Confidence::Medium, Confidence::Low]
            .iter()
            .map(|c| c.as_str().to_string())
            .collect();
        assert_eq!(
            enum_vals, expected,
            "confidence enum must equal the Confidence variants' as_str() values"
        );
        // Every listed value must round-trip through serde into a Confidence.
        for v in &enum_vals {
            let c: Confidence = serde_json::from_value(Value::String(v.clone()))
                .unwrap_or_else(|_| panic!("{v} is not a valid Confidence"));
            assert_eq!(c.as_str(), v);
        }
    }

    #[test]
    fn schema_kind_enum_is_the_planner_subset_of_task_kind() {
        let schema = planner_output_schema();
        let kinds = string_array(&schema, "/properties/tasks/items/properties/kind/enum");
        assert_eq!(
            kinds,
            vec!["project_task".to_string(), "investigation".to_string()],
            "kind enum must be the Planner's project_task/investigation subset"
        );
        // Each listed value is a genuine TaskKind, and matches the intended variant.
        let parsed: Vec<TaskKind> = kinds
            .iter()
            .map(|v| {
                serde_json::from_value(Value::String(v.clone()))
                    .unwrap_or_else(|_| panic!("{v} is not a valid TaskKind"))
            })
            .collect();
        assert_eq!(parsed, vec![TaskKind::ProjectTask, TaskKind::Investigation]);
    }

    #[test]
    fn schema_effort_enum_matches_effort_level_minus_max() {
        let schema = planner_output_schema();
        let efforts = string_array(&schema, "/properties/tasks/items/properties/effort/enum");
        assert_eq!(
            efforts,
            vec![
                "trivial".to_string(),
                "small".to_string(),
                "medium".to_string(),
                "large".to_string()
            ],
            "effort enum must be the non-max EffortLevel values"
        );
        let parsed: Vec<EffortLevel> = efforts
            .iter()
            .map(|v| {
                serde_json::from_value(Value::String(v.clone()))
                    .unwrap_or_else(|_| panic!("{v} is not a valid EffortLevel"))
            })
            .collect();
        assert_eq!(
            parsed,
            vec![
                EffortLevel::Trivial,
                EffortLevel::Small,
                EffortLevel::Medium,
                EffortLevel::Large
            ]
        );
        // `max` is a real EffortLevel but deliberately excluded (human-only).
        assert!(
            !efforts.contains(&"max".to_string()),
            "effort enum must not offer the human-only `max`"
        );
        assert_eq!(EffortLevel::Max.as_str(), "max");
    }

    #[test]
    fn schema_conformant_document_deserializes_into_planner_output() {
        // A document that satisfies every `required` the schema lists, using
        // legal enum values, must deserialize into PlannerOutput — proving the
        // schema and the deserialization target agree.
        let doc = json!({
            "tasks": [{
                "handle": "schema",
                "name": "Add schema",
                "description": "Add the schema types.",
                "kind": "project_task",
                "effort": "small",
                "ordinal": 1,
                "deferred": false
            }],
            "edges": [{ "dependent": "impl", "prerequisite": "schema" }],
            "merge_order_hints": [{ "task_a": "schema", "task_b": "impl", "reason": "shared config module" }],
            "confidence": "high",
            "breakdown_found": true,
            "notes": "Clear breakdown.",
            "effort_audit": ["[effort-classification] level=`small`"]
        });
        let output: PlannerOutput = serde_json::from_value(doc).expect("schema-conformant document deserializes");
        assert_eq!(output.tasks[0].kind, TaskKind::ProjectTask);
        assert_eq!(output.tasks[0].effort, EffortLevel::Small);
        assert!(!output.tasks[0].deferred);
        assert_eq!(output.edges[0].prerequisite, "schema");
        assert_eq!(output.merge_order_hints[0].task_a, "schema");
        assert_eq!(output.confidence, Confidence::High);
    }

    #[test]
    fn document_missing_a_required_field_fails_to_deserialize() {
        // Same document minus `confidence` (a schema-required field) must not
        // deserialize — pinning that the required list is load-bearing.
        let doc = json!({
            "tasks": [],
            "edges": [],
            "breakdown_found": false,
            "notes": "",
            "effort_audit": []
        });
        let result: Result<PlannerOutput, _> = serde_json::from_value(doc);
        assert!(
            result.is_err(),
            "a document missing the required `confidence` field must not deserialize"
        );
    }

    #[test]
    fn project_plan_renders_the_same_entries_edges_and_estimates() {
        let plan = ProjectPlan {
            entries: vec![
                ProjectPlanEntry {
                    handle: Some("storage".into()),
                    title: "Add storage".into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Create the table".into()],
                    likely_changed_files: vec!["src/schema.rs".into(), "src/migrations/*.rs (~2 files)".into()],
                    estimated_changed_files: 3,
                    estimated_changed_lines: 250,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Storage lands first.".into(),
                    description: "Persist the plan.".into(),
                    ordinal: None,
                    deferred: false,
                },
                ProjectPlanEntry {
                    handle: None,
                    title: "Wire the CLI".into(),
                    kind: TaskKind::Investigation,
                    deliverables: vec!["Submit the plan".into()],
                    likely_changed_files: vec!["src/cli.rs".into()],
                    estimated_changed_files: 1,
                    estimated_changed_lines: 100,
                    generated_deletions: None,
                    effort: EffortLevel::Trivial,
                    reasoning: "The CLI is the worker-facing seam.".into(),
                    description: "Add the verb.".into(),
                    ordinal: None,
                    deferred: false,
                },
            ],
            edges: vec![
                ProposedEdge {
                    dependent: "Wire the CLI".into(),
                    prerequisite: "storage".into(),
                },
                ProposedEdge {
                    dependent: "task_existing".into(),
                    prerequisite: "Wire the CLI".into(),
                },
            ],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "Storage first.\nThen the CLI.".into(),
        };
        let rendered = plan.render_markdown();
        assert_eq!(rendered.matches("Storage first. Then the CLI.").count(), 1);
        assert!(rendered.contains("### Add storage"));
        assert!(rendered.contains("### Wire the CLI"));
        assert!(rendered.contains("Task kind: investigation"));
        assert!(rendered.contains("Estimated size: ~3 files / ~250 changed lines"));
        assert!(rendered.contains("Dependencies: Add storage"));
        assert!(rendered.contains("Dependencies involving existing tasks:"));
        assert!(rendered.contains("task_existing depends on Wire the CLI"));
        // Keep labels outside the preceding list's lazy continuation so the
        // generated section can be inserted without a formatter rewriting it.
        assert!(rendered.contains("Major deliverables:\n\n1. Create the table"));
        assert!(rendered.contains("Create the table\n\nLikely changed files:\n\n- "));
        assert!(rendered.contains("(~2 files)\n\nEstimated size:"));
        assert!(rendered.contains("Dependencies involving existing tasks:\n\n- "));
    }
    #[test]
    fn llm_edges_and_hints_remain_lenient() {
        let edge: ProposedEdge =
            serde_json::from_value(json!({"dependent":"a", "prerequisite":"b", "reason":"storage first"})).unwrap();
        assert_eq!(edge.prerequisite, "b");
        let hint: ProposedMergeOrderHint =
            serde_json::from_value(json!({"task_a":"a", "task_b":"b", "reason":"overlap", "extra":true})).unwrap();
        assert_eq!(hint.reason, "overlap");
    }
}
