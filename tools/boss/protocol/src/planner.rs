//! Planner contract types shared between `boss-engine` callers and tests.
//!
//! Worker-submitted project plans and the deterministic materializer contract.
//!
//! See `tools/boss/docs/designs/auto-populate-project-tasks-on-design-pr-merge.md`
//! for the full design.

use serde::{Deserialize, Serialize};
#[cfg(test)]
use serde_json::json;

use crate::{EffortLevel, ProjectPlanMergeApproval, ProjectPlanMergeDisclosures, TaskKind};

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

/// One implementation entry or required human step in a project plan.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanEntry {
    /// Explicit target repository (GitHub slug, SSH remote, or HTTPS URL).
    /// Omitted entries inherit the design project's repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_repo_remote_url: Option<String>,
    /// Optional proposal-local edge identifier. Edges may use this or `title`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Stable identity kept across plan corrections so the engine can match
    /// this entry to its existing task. Optional on plans stored before this
    /// field existed; an updated plan should keep the value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(alias = "name")]
    pub title: String,
    pub kind: TaskKind,
    #[serde(default)]
    #[builder(default)]
    pub deliverables: Vec<String>,
    #[serde(default)]
    #[builder(default)]
    pub likely_changed_files: Vec<String>,
    #[serde(default, alias = "estimated_files")]
    #[builder(default)]
    pub estimated_changed_files: usize,
    #[serde(default, alias = "estimated_lines")]
    #[builder(default)]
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
    /// Marks this entry as a required manual step for the repo owner.
    /// Created as a `human_driven` task; never dispatched to a worker.
    /// Size and file estimates do not apply when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_step: Option<ProjectPlanHumanStep>,
}

/// Required manual setup metadata for a human-step plan entry.
///
/// All four fields are validated as non-empty by `planner-validation`.
/// Fields default during deserialization so missing fields produce
/// accumulated field-level validation errors explaining the bar.
#[derive(bon::Builder, Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanHumanStep {
    #[serde(default)]
    #[builder(default)]
    pub action: String,
    #[serde(default)]
    #[builder(default)]
    pub why_required: String,
    #[serde(default)]
    #[builder(default)]
    pub why_human: String,
    #[serde(default)]
    #[builder(default)]
    pub done_when: String,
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
                "\n\nGenerated deletions: ~{} lines ({})",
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
        let human_count = self.entries.iter().filter(|entry| entry.human_step.is_some()).count();
        let in_scope_count = self
            .entries
            .iter()
            .filter(|entry| !entry.deferred && entry.human_step.is_none())
            .count();
        let deferred_count = self.entries.iter().filter(|entry| entry.deferred).count();
        if human_count == 0 {
            out.push_str(&format!(
                "Breakdown size: {} entries ({} in-scope, {} deferred) — {}\n\n",
                self.entries.len(),
                in_scope_count,
                deferred_count,
                self.notes.split_whitespace().collect::<Vec<_>>().join(" ")
            ));
        } else {
            let human_noun = if human_count == 1 { "human step" } else { "human steps" };
            out.push_str(&format!(
                "Breakdown size: {} entries ({} in-scope, {} deferred, {} {human_noun}) — {}\n\n",
                self.entries.len(),
                in_scope_count,
                deferred_count,
                human_count,
                self.notes.split_whitespace().collect::<Vec<_>>().join(" ")
            ));
        }
        for entry in &self.entries {
            out.push_str(&format!("### {}\n\n", entry.title.trim()));
            if let Some(step) = &entry.human_step {
                out.push_str("**Owner action (human task — no worker will be started)**\n\n");
                if !entry.description.trim().is_empty() {
                    out.push_str(entry.description.trim());
                    out.push_str("\n\n");
                }
                if let Some(repo) = &entry.target_repo_remote_url {
                    out.push_str(&format!("Target repository: `{}`\n\n", repo.trim()));
                }
                out.push_str(&format!("Action: {}\n\n", step.action.trim()));
                out.push_str(&format!("Why required: {}\n\n", step.why_required.trim()));
                out.push_str(&format!("Why human: {}\n\n", step.why_human.trim()));
                out.push_str(&format!("Done when: {}\n\n", step.done_when.trim()));
                out.push_str(&format!("Reasoning: {}\n\n", entry.reasoning.trim()));
                out.push_str(if entry.deferred {
                    "Scope: deferred (future / not a v1 blocker)\n\n"
                } else {
                    "Scope: in-scope\n\n"
                });
            } else {
                if !entry.description.trim().is_empty() {
                    out.push_str(entry.description.trim());
                    out.push_str("\n\n");
                }
                if let Some(repo) = &entry.target_repo_remote_url {
                    out.push_str(&format!("Target repository: `{}`\n\n", repo.trim()));
                }
                out.push_str(&format!("Task kind: {}\n\n", entry.kind));
                out.push_str(&entry.render_footprint_markdown());
                out.push_str("\n\n");
                out.push_str(&format!("Reasoning: {}\n\n", entry.reasoning.trim()));
                out.push_str(if entry.deferred {
                    "Scope: deferred (future / not a v1 blocker)\n\n"
                } else {
                    "Scope: in-scope\n\n"
                });
                out.push_str(&format!("Effort: {}\n\n", entry.effort));
            }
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
    AwaitingMergeApproval,
    ChangesRequested,
    Escalated,
}

impl ProjectPlanReviewStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::AwaitingMergeApproval => "awaiting_merge_approval",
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
            "awaiting_merge_approval" => Ok(Self::AwaitingMergeApproval),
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
    MergeSignoff,
    RequestChanges,
    Escalate,
}

impl ProjectPlanReviewVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::MergeSignoff => "merge_signoff",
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
            "merge_signoff" => Ok(Self::MergeSignoff),
            "request_changes" => Ok(Self::RequestChanges),
            "escalate" => Ok(Self::Escalate),
            other => Err(format!("unknown project plan review verdict `{other}`")),
        }
    }
}

/// Snapshot of the in-scope plan footprint at a completed review.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectPlanSize {
    pub rows: usize,
    pub deferred_rows: usize,
    pub estimated_changed_files: usize,
    pub estimated_changed_lines: usize,
}

/// A proposal only: the reviewer cannot authorize removing a requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanSimplerApproach {
    pub description: String,
    pub gives_up: String,
    pub dropped_requirement: String,
}

/// Causal explanation of stalled review, including the owner's alternative.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanConvergence {
    pub trend: String,
    pub cause: String,
    pub cost_assessment: String,
    pub simpler_approach: Option<ProjectPlanSimplerApproach>,
    pub no_simpler_approach: Option<String>,
    /// Absent on rounds recorded before reviewers were asked for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<ProjectPlanConvergenceSummary>,
}

/// Short, complete versions of the passages an owner reads first. The owner
/// card leads with these and keeps the full passages below. An over-long
/// version is refused, never truncated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectPlanConvergenceSummary {
    pub cause: String,
    /// Why to take the simpler approach. Required with `simpler_approach`.
    #[serde(default)]
    pub approach: Option<String>,
    /// What the simpler approach gives up. Required with `simpler_approach`.
    #[serde(default)]
    pub gives_up: Option<String>,
    /// Why nothing is better. Required when there is no simpler approach.
    #[serde(default)]
    pub no_simpler_approach: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_size: Option<ProjectPlanSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub convergence: Option<ProjectPlanConvergence>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_disclosures: Option<ProjectPlanMergeDisclosures>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_approval: Option<ProjectPlanMergeApproval>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub history: Vec<ProjectPlanReviewRound>,
}

/// Worker-stated identity mapping from a new plan entry to an old one.
///
/// Used when the stored plan has entries without [`ProjectPlanEntry::id`].
/// `previous` is the old entry's handle or exact title; the engine never
/// guesses from similar titles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanEntryContinuation {
    /// New entry identity: its `id`, else handle, else exact title.
    pub new: String,
    /// Old entry identity: handle or exact title of the stored entry.
    pub previous: String,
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
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProjectPlanProposalPayload {
    pub design_task_id: String,
    pub submitted_execution_id: String,
    pub pr_url: Option<String>,
    pub pr_head_sha: Option<String>,
    pub plan: ProjectPlan,
    /// Worker-stated mapping of new entries onto old ones when the stored
    /// plan has entries without `id`. Extracted from the worker JSON before
    /// `ProjectPlan` is decoded. Empty on first-time plans and when every
    /// stored entry already has an id.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub continues: Vec<PlanEntryContinuation>,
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
    /// Explicit target repository (GitHub slug, SSH remote, or HTTPS URL).
    /// Omitted entries inherit the design project's repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_repo_remote_url: Option<String>,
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
    /// When `true`, the Materializer files the row with `tasks.human_driven = 1`
    /// and `autostart = false` so no worker is ever started for it.
    #[serde(default)]
    #[builder(default)]
    pub human_driven: bool,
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

/// A validated task graph for deterministic materialisation and stored run history.
/// Worker-submitted project plans are converted into this representation.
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
    /// Derived from the submitted entries during deterministic conversion.
    /// Stored run history and CLI responses preserve it on round trips.
    #[serde(default)]
    #[builder(default)]
    pub effort_audit: Vec<String>,
}

// ---------------------------------------------------------------------------
// Apply result
// ---------------------------------------------------------------------------

/// Result returned by `Materializer::apply` after a successful (or partially
/// deduped) application of a [`PlannerOutput`] proposal.
#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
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
    #[builder(default)]
    pub merge_order_edges_created: usize,
    /// Names of tasks held with a visible repository mismatch because their
    /// plan entry declares a repository their product does not work in.
    #[serde(default)]
    #[builder(default)]
    pub repository_held: Vec<String>,
    /// Names of existing tasks whose plan entry declares a different
    /// repository but which were left untouched because they had already
    /// started or carry their own repository declaration.
    #[serde(default)]
    #[builder(default)]
    pub repository_disagreements: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn planner_output_round_trips() {
        let output = PlannerOutput {
            tasks: vec![ProposedTask {
                target_repo_remote_url: None,
                handle: "schema".into(),
                name: "Add schema".into(),
                description: "Add the schema types.".into(),
                kind: TaskKind::ProjectTask,
                effort: EffortLevel::Small,
                ordinal: 1,
                deferred: false,
                human_driven: false,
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
        let result = ApplyResult::builder()
            .created(vec!["task_abc".into(), "task_def".into()])
            .skipped(vec!["Existing task".into()])
            .edges_created(1)
            .merge_order_edges_created(2)
            .build();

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
                    target_repo_remote_url: None,
                    handle: Some("storage".into()),
                    id: None,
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
                    human_step: None,
                },
                ProjectPlanEntry {
                    target_repo_remote_url: None,
                    handle: None,
                    id: None,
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
                    human_step: None,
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

    #[test]
    fn human_step_renders_owner_action_without_code_footprint() {
        let plan = ProjectPlan {
            entries: vec![
                ProjectPlanEntry {
                    target_repo_remote_url: None,
                    id: None,
                    handle: Some("setup".into()),
                    title: "Set up TestFlight app record".into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec![],
                    likely_changed_files: vec![],
                    estimated_changed_files: 0,
                    estimated_changed_lines: 0,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Required before uploads can run.".into(),
                    description: "Complete the TestFlight setup checklist.".into(),
                    ordinal: None,
                    deferred: false,
                    human_step: Some(ProjectPlanHumanStep {
                        action: "Create app record, provisioning profile, four Buildkite secrets, and pipeline.".into(),
                        why_required: "Release pipeline ships inert without these credentials and records.".into(),
                        why_human: "Requires Apple Developer sign-in and Buildkite secret creation.".into(),
                        done_when: "App record, profile, secrets, and pipeline exist.".into(),
                    }),
                },
                ProjectPlanEntry {
                    target_repo_remote_url: None,
                    id: None,
                    handle: Some("wire".into()),
                    title: "Wire release step".into(),
                    kind: TaskKind::ProjectTask,
                    deliverables: vec!["Add pipeline step".into()],
                    likely_changed_files: vec!["ci/release.yml".into()],
                    estimated_changed_files: 1,
                    estimated_changed_lines: 40,
                    generated_deletions: None,
                    effort: EffortLevel::Small,
                    reasoning: "Depends on setup.".into(),
                    description: "Hook up upload step.".into(),
                    ordinal: None,
                    deferred: false,
                    human_step: None,
                },
            ],
            edges: vec![ProposedEdge {
                dependent: "wire".into(),
                prerequisite: "setup".into(),
            }],
            merge_order_hints: vec![],
            confidence: Confidence::High,
            notes: "One code task and one required manual setup step.".into(),
        };
        let rendered = plan.render_markdown();
        assert!(rendered.contains("Breakdown size: 2 entries (1 in-scope, 0 deferred, 1 human step)"));
        assert!(rendered.contains("**Owner action (human task — no worker will be started)**"));
        assert!(
            rendered.contains("Action: Create app record, provisioning profile, four Buildkite secrets, and pipeline.")
        );
        assert!(rendered.contains("Why required: Release pipeline ships inert without these credentials and records."));
        assert!(rendered.contains("Why human: Requires Apple Developer sign-in and Buildkite secret creation."));
        assert!(rendered.contains("Done when: App record, profile, secrets, and pipeline exist."));
        assert!(!rendered.contains("Major deliverables:\n\n\n"));
        assert!(rendered.contains("Dependencies: Set up TestFlight app record"));
        assert_eq!(rendered.matches("Estimated size:").count(), 1);
    }

    #[test]
    fn partial_human_step_deserializes_with_defaulted_fields() {
        let plan: ProjectPlan = serde_json::from_value(json!({
            "entries": [{
                "title": "Verify release",
                "kind": "project_task",
                "effort": "small",
                "reasoning": "Missing metadata.",
                "description": "Missing required fields.",
                "human_step": {
                    "action": "   "
                }
            }],
            "notes": "Test partial human_step deserialization."
        }))
        .expect("partial human_step should deserialize so field validation runs");
        let step = plan.entries[0].human_step.as_ref().unwrap();
        assert_eq!(step.action, "   ");
        assert!(step.why_required.is_empty());
        assert!(step.why_human.is_empty());
        assert!(step.done_when.is_empty());
        assert!(plan.entries[0].deliverables.is_empty());
        assert_eq!(plan.entries[0].estimated_changed_files, 0);
    }
}
