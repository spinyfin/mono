//! The `WorkItem` sum type over tasks and projects, its patch and
//! external-ref types, and worktree metadata.

use super::dependency::WorkItemDependency;
use super::idea::Idea;
use super::product::Product;
use super::project::Project;
use super::task::{Task, TaskRuntime};
use crate::{Attention, AttentionGroup, PlannerRunSummary, WorkAttentionItem};
use serde::{Deserialize, Serialize};

/// Input to `LinkWorkItemExternalRef`: manually bind a work item to a
/// specific upstream issue. The engine stores `kind`/`canonical_id` in
/// the `tasks.external_ref_*` columns so the reconciler can start
/// mirroring state for the row on its next tick. The `raw` blob and
/// `web_url` are populated by the engine from the tracker's
/// `fetch_item` response; the caller does not supply them here.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LinkExternalRefInput {
    /// Stable tracker-specific id (`"spinyfin/mono#560"` for GitHub).
    pub canonical_id: String,

    pub work_item_id: String,
    /// Tracker discriminator matching `products.external_tracker_kind`
    /// for the work item's product.
    pub kind: String,
}

/// One work item bound to a given PR number, together with the
/// revisions in that PR's chain. Returned by
/// [`crate::wire::FrontendRequest::FindWorkItemsByPr`].
///
/// `owner` is the row that owns the `pr_url` — the chain root, which
/// may be any kind (`project_task`, `chore`, `design`,
/// `investigation`). `revisions` are the `kind = 'revision'`
/// descendants that committed to the same PR branch without owning a
/// `pr_url` of their own; they carry `revision_seq` /
/// `revision_parent_pr_url` projections and are ordered by sequence
/// (R1, R2, …). Empty when the owner has no revisions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrWorkItemMatch {
    pub owner: Task,
    #[serde(default)]
    pub revisions: Vec<Task>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "item_type", rename_all = "snake_case")]
pub enum WorkItem {
    Product(Product),
    Project(Project),
    Task(Task),
    Chore(Task),
}

impl WorkItem {
    /// The primary id of any `WorkItem` variant, for callers that just need a
    /// string to compare/print regardless of kind.
    pub fn primary_id(&self) -> &str {
        match self {
            WorkItem::Product(p) => &p.id,
            WorkItem::Project(p) => &p.id,
            WorkItem::Task(t) | WorkItem::Chore(t) => &t.id,
        }
    }

    /// The owning product's id — the product's own id for a `Product`,
    /// otherwise the `product_id` foreign key every other variant carries.
    pub fn product_id(&self) -> &str {
        match self {
            WorkItem::Product(p) => &p.id,
            WorkItem::Project(p) => &p.product_id,
            WorkItem::Task(t) | WorkItem::Chore(t) => &t.product_id,
        }
    }
}

/// Stable upstream pointer stored on a work item that has been linked to
/// an external tracker issue. All three `kind`/`canonical_id`/`raw` fields
/// mirror the corresponding `tasks.external_ref_*` columns; `web_url` is
/// the canonical browser URL for the upstream issue (derived by the engine
/// at read time, not stored). See the external-tracker sync design.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemExternalRef {
    /// Stable opaque id used as the reconciler's lookup key.
    /// For GitHub: `"spinyfin/mono#560"`.
    pub canonical_id: String,

    /// Tracker discriminator (`"github"`, eventually `"jira"`, etc.).
    pub kind: String,

    /// Tracker-specific extras opaque to the engine. For GitHub: the
    /// `project_item_id` needed for status-field reads/writes.
    pub raw: serde_json::Value,

    /// Canonical browser URL for the upstream issue. Derived at read
    /// time by the engine; not stored in the DB.
    pub web_url: String,

    /// Unix-seconds string of the last successful upstream→Boss
    /// reconcile. `None` until the first reconcile completes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<String>,

    /// Unix-seconds string when the binding was cleared because the
    /// upstream item disappeared from the product's configured scope.
    /// `None` while the binding is active. Retained so the reconciler
    /// can re-bind automatically if the item reappears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unbound_at: Option<String>,
}

/// What a park request does to the item's wake date.
///
/// A parked item with a date is un-parked by the engine when that instant
/// arrives. Leaving the date out of a request (`None`) keeps whatever date the
/// item already has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParkWake {
    /// Park until this RFC 3339 instant, or move an existing date to it.
    At(String),
    /// Remove the date and leave the item parked.
    Clear,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemPatch {
    /// Flip the `autostart` flag. `None` → leave unchanged.
    /// `Some(true)` → enable auto-dispatch; `Some(false)` → disable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autostart: Option<bool>,

    /// Acknowledge the item's [`crate::Task::auto_stop_notice`] up to and
    /// including this ledger row id (the notice's `audit_id`). `None` → leave
    /// unchanged. A stop recorded after this id is not acknowledged, and an
    /// older acknowledgment is never lowered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledge_auto_stop_through: Option<i64>,

    /// Flip the `deferred` (future-scope) classification. `None` → leave
    /// unchanged. `Some(false)` approves the item (pulls it into scope so
    /// it can be dispatched); `Some(true)` re-defers it. See
    /// [`crate::Task::deferred`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deferred: Option<bool>,

    /// Flip the `human_driven` classification. `None` → leave unchanged.
    /// `Some(true)` marks the row as human-driven (no agent worker; close
    /// only via `boss task complete --summary`). `Some(false)` clears the
    /// flag so the row behaves as ordinary agent work again. See
    /// [`crate::Task::human_driven`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub human_driven: Option<bool>,

    /// Set or clear the coordinator's design-only driver reasoning-effort
    /// escalation. `None` leaves it unchanged; the engine accepts `true` only
    /// for `kind = design` and rejects design postmortems and other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_reasoning_effort_xhigh: Option<bool>,

    /// Set the human close-out summary for a human-driven row. Required
    /// (non-empty) when moving a human-driven row to `done` via the
    /// complete ritual. `None` → leave unchanged. `Some("")` is rejected
    /// on human-driven close. See [`crate::Task::completion_summary`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_summary: Option<String>,

    /// Set or clear the `blocked_reason` field. `None` → leave unchanged.
    /// `Some("")` → clear (write NULL). Any non-empty string is stored verbatim
    /// (e.g. `"merge_conflict"`, `"ci_failure"`). Manual escape hatch for
    /// clearing stale reasons the automated sweepers missed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,

    /// Set or clear the `blocked_detail` field — the verbatim, untruncated
    /// long-form explanation of `blocked_reason`, rendered as a tooltip on
    /// the pill. `None` → leave unchanged. `Some("")` → clear (write NULL).
    /// The engine clears this alongside `blocked_reason` whenever the
    /// latter is cleared or the status leaves `blocked` — a detail can't
    /// outlive its label. Unlike `blocked_reason`, this field has no
    /// length limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_detail: Option<String>,

    /// Set or clear `archived_reason` on a task. `None` → leave unchanged.
    /// `Some("")` → clear (write NULL). A non-empty string is stored
    /// verbatim. Required when an automated actor (`boss`, `engine`,
    /// `boothby`, `progression`) moves the row to `archived`; optional for a human
    /// archive. When the actor is `boothby` and this field is omitted,
    /// the engine fills it from the armed Boothby action's rationale.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived_reason: Option<String>,

    /// Product-level default model. Only honoured on
    /// product-targeted updates; ignored when patching a task/chore/
    /// project. `None` → leave unchanged. `Some("")` → clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,

    /// Product-level default driver. Only honoured on product-targeted
    /// updates. `None` → leave unchanged. `Some("")` → clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_driver: Option<String>,

    pub description: Option<String>,
    /// Allow deliberate clearing or shrinking below 10% of a description of at least 500 bytes.
    /// Placeholder values (`null`, `undefined`, `None`) remain invalid on update.
    #[serde(default)]
    #[builder(default)]
    pub force_shrink: bool,
    /// Product-level design-task repo override. Only honoured on
    /// product-targeted updates; ignored when patching a task /
    /// chore / project. `None` → leave unchanged. `Some("")` →
    /// clear (write NULL). Stored canonicalised.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_repo: Option<String>,

    /// Product-level dispatch preamble. Only honoured on
    /// product-targeted updates. `None` → leave unchanged.
    /// `Some("")` → clear.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dispatch_preamble: Option<String>,

    /// Product-level design guidance, injected only into the design-family
    /// prompt directive. Only honoured on product-targeted updates. `None` →
    /// leave unchanged. `Some("")` → clear. See [`Product::design_guidance`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design_guidance: Option<String>,

    /// Product-level investigation-task ("docs") repo override. Only
    /// honoured on product-targeted updates; ignored when patching a
    /// task / chore / project. `None` → leave unchanged. `Some("")` →
    /// clear (write NULL → fall through to `BOSS_USER_DOCS_REPO`).
    /// Stored canonicalised. See [`Product::docs_repo`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docs_repo: Option<String>,

    /// Effort estimate to apply on this update. `None` → leave the
    /// existing column value alone. `Some("")` → clear the column
    /// (write NULL). Any other string is validated against the
    /// [`EffortLevel`] enum at the engine boundary; invalid values
    /// reject the entire patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_level: Option<String>,

    /// Set or clear the heuristic matched-rule provenance for
    /// `effort_level` (see [`crate::Task::effort_matched_rule`]).
    /// `None` → leave unchanged. `Some("")` → clear (write NULL). A
    /// non-empty string is stored verbatim. When `effort_level` is
    /// patched without also supplying provenance, the engine clears
    /// both provenance columns so a hand-set level is detectable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_matched_rule: Option<String>,

    /// Set or clear the heuristic reasons provenance for `effort_level`
    /// (see [`crate::Task::effort_reasons`]). Same empty-string-clears
    /// contract as [`Self::effort_matched_rule`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort_reasons: Option<String>,

    pub goal: Option<String>,
    /// Model slug override. `None` → leave unchanged. `Some("")` →
    /// clear the column. Any other string is stored verbatim (no
    /// validation — `claude` is the source of truth on slugs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,

    /// Reasoning mode to apply on this update. `None` → leave the existing
    /// column value alone. `Some("")` → clear the column (write NULL, so the
    /// row falls back to the dispatcher's legacy effort-table path). Any
    /// other string is validated against the
    /// [`ReasoningMode`](crate::ReasoningMode) enum at the engine boundary;
    /// invalid values reject the entire patch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<String>,

    /// Driver override. `None` → leave unchanged. `Some("")` → clear.
    /// Any other string is stored verbatim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,

    pub name: Option<String>,
    pub ordinal: Option<i64>,
    pub pr_url: Option<String>,
    pub priority: Option<String>,

    /// Park (`Some(true)`) or un-park (`Some(false)`) a task, chore or
    /// project. `None` → leave unchanged. Only the human and boss caller
    /// tiers may set it; the engine refuses every other tier at the write
    /// boundary, the way it refuses a raise to `critical`. A parking patch
    /// carries only `parked` / `parked_reason` / `parked_wake`: park and
    /// un-park are their
    /// own request ([`crate::FrontendRequest::ParkWorkItem`] builds exactly
    /// this patch), so they never ride along with an unrelated edit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<bool>,

    /// Optional free-text reason recorded with a park. Ignored unless
    /// `parked` is `Some(true)`; an empty string records no reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_reason: Option<String>,

    /// Set, move or remove the wake date of a park. Only valid when `parked`
    /// is `Some(true)`; any other combination is refused. `None` leaves the
    /// date unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked_wake: Option<ParkWake>,

    /// Move a leaf work item's project membership. `None` → leave
    /// unchanged. `Some("")` → move to the no-project state: a
    /// `project_task` becomes a `chore` and its `ordinal` is cleared.
    /// `Some(<project id>)` → move into that project (must belong to
    /// the same product as the task): a `chore` becomes a
    /// `project_task` and is assigned a fresh next-ordinal in the
    /// target project via the same allocator task creation uses. A
    /// no-op when the target is the item's current project. Only
    /// `chore` and `project_task` rows are movable — `design`,
    /// `investigation`, `revision`, `design_postmortem`, `followup`,
    /// and the legacy generic `task` kind carry their own membership
    /// semantics and reject this patch. When both `project_id` and
    /// `ordinal` are set on the same patch, the project move's
    /// auto-assigned ordinal wins. Only honoured on task/chore
    /// updates; ignored for product/project.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub repo_remote_url: Option<String>,
    /// Declared repository this item's work belongs to. Stored on the
    /// item's target-repo declaration, not `repo_remote_url` (a per-task
    /// override the product-repo invariant refuses). `None` leaves any
    /// existing declaration unchanged. A non-empty value records the
    /// declaration so dispatch can hold the item when it disagrees with
    /// the product's repository. An empty string is rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_repo_remote_url: Option<String>,
    pub status: Option<String>,
    /// Product-level worker branch-name prefix. Only honoured on
    /// product-targeted updates; ignored when patching a task / chore /
    /// project. `None` → leave unchanged. `Some("")` → clear (write
    /// NULL → engine default `boss/`). Stored canonicalised with a
    /// trailing `/`. See [`Product::worker_branch_prefix`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_branch_prefix: Option<String>,

    /// Replace the full free-form tag set on a leaf work item. `None` →
    /// leave unchanged. `Some(vec![])` → clear all tags. Applied before
    /// [`add_tags`](Self::add_tags) / [`remove_tags`](Self::remove_tags)
    /// when those are also set in the same patch. Only honoured on
    /// task/chore updates; ignored for product/project. Validated
    /// against [`crate::WORK_ITEM_TAG_MAX_LEN`] /
    /// [`crate::WORK_ITEM_TAG_MAX_COUNT`] at the engine boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,

    /// Tags to append (order-preserving, de-duplicated against the
    /// current set). Applied after [`tags`](Self::tags) when both are
    /// set. `None` → no adds. Only honoured on task/chore updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add_tags: Option<Vec<String>>,

    /// Tags to remove (exact string match). Applied after
    /// [`tags`](Self::tags) / [`add_tags`](Self::add_tags). Unknown
    /// names are ignored. `None` → no removes. Only honoured on
    /// task/chore updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remove_tags: Option<Vec<String>>,
}

/// One work item sharing a short id with others, offered so the user can
/// pick which product's row a chat link meant. Product name and title
/// appear on the user surface; `id` and `product_slug` give CLI callers
/// actionable selectors (`task_…` / `proj_…` and `slug/n`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkItemRevealChoice {
    pub id: String,
    pub name: String,
    pub product_name: String,
    #[serde(default)]
    pub product_slug: String,
    pub status: String,
}

impl WorkItemPatch {
    /// `true` when this patch asks anything of the item's park.
    pub fn touches_park(&self) -> bool {
        self.parked.is_some() || self.parked_reason.is_some() || self.parked_wake.is_some()
    }

    /// `true` when this patch asks to park or un-park and changes nothing
    /// else. Compared against the serialized default patch rather than a
    /// field list, so a field added to the patch later is covered without
    /// anyone remembering to extend this check.
    pub fn is_parking_only(&self) -> bool {
        if !self.touches_park() {
            return false;
        }
        let mut rest = self.clone();
        rest.parked = None;
        rest.parked_reason = None;
        rest.parked_wake = None;
        matches!(
            (serde_json::to_value(&rest), serde_json::to_value(WorkItemPatch::default())),
            (Ok(rest), Ok(empty)) if rest == empty
        )
    }

    /// `true` when this patch sets the description and changes nothing else.
    /// `force_shrink` only permits a much shorter description, so it may ride
    /// along. Compared against the serialized default patch for the reason
    /// given on [`Self::is_parking_only`].
    pub fn is_description_only(&self) -> bool {
        if self.description.is_none() {
            return false;
        }
        let mut rest = self.clone();
        rest.description = None;
        rest.force_shrink = false;
        matches!(
            (serde_json::to_value(&rest), serde_json::to_value(WorkItemPatch::default())),
            (Ok(rest), Ok(empty)) if rest == empty
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkTree {
    pub chores: Vec<Task>,
    /// Every `work_item_dependencies` edge whose dependent belongs to
    /// this product. Lets the kanban resolve "blocked by <prereq>"
    /// labels (and any future dep affordance) without an N+1 round
    /// trip — clients already have every task/chore/project name.
    #[serde(default)]
    pub dependencies: Vec<WorkItemDependency>,

    pub product: Product,
    pub projects: Vec<Project>,
    #[serde(default)]
    pub task_runtimes: Vec<TaskRuntime>,

    pub tasks: Vec<Task>,
    /// Ideas for this product. Zero new subscription machinery — the
    /// worktree fetch and its `work.product.<id>` invalidation topic are
    /// the same ones every other product-scoped entity uses. Optional
    /// for backward compatibility with a payload captured before this
    /// field existed.
    #[serde(default)]
    pub ideas: Vec<Idea>,
    /// Product-scoped operational alerts, including resolved items, matching
    /// `list_attention_items_for_work_item` for this product.
    #[serde(default)]
    #[builder(default)]
    pub attention_items: Vec<WorkAttentionItem>,
    /// Open and partially answered groups, matching `list_attention_groups`.
    #[serde(default)]
    #[builder(default)]
    pub attention_groups: Vec<AttentionGroup>,
    /// Members of the included groups, bucketed by `group_id` by clients.
    #[serde(default)]
    #[builder(default)]
    pub attention_members: Vec<Attention>,
    /// Per project, the latest settled (non-`running`) planner run, without
    /// blobs. At most one entry per project; projects that never had a
    /// settled run have none. Full history stays on `list_planner_runs`.
    #[serde(default)]
    #[builder(default)]
    pub planner_runs: Vec<PlannerRunSummary>,
    /// Per-bucket Done-section counts and scope metadata when selective
    /// Done-section loading was requested on `GetWorkTree`. Empty (and
    /// omitted from the wire) for legacy full-tree fetches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub done_sections: Vec<crate::DoneSectionSummary>,
    /// Compact metadata for tasks/chores omitted from `tasks`/`chores`
    /// (in collapsed Done buckets) that are referenced by a visible item's
    /// dependency edge. Empty (and omitted from the wire) for full-tree
    /// fetches or when no visible dependency references a collapsed item.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub dependency_refs: Vec<crate::WorkItemReference>,
    /// Peers of `dependencies` edges that belong to another product and so
    /// are absent from this tree. Empty (and omitted from the wire) when
    /// every edge stays inside the product.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub external_dependency_refs: Vec<crate::ExternalDependencyRef>,
}
