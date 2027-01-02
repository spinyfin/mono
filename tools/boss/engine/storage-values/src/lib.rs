//! Owned values and pure shared policy needed by engine storage and its services.
//! Database mapping, service orchestration, and I/O remain in their service owners.

mod bedrock_activity;
pub use bedrock_activity::BedrockActivitySample;
mod experiment_enrolment;
pub use experiment_enrolment::{Enrolment, experiment_enrolment};

use serde::{Deserialize, Serialize};

pub mod attention_kinds;
pub mod attention_lifecycle;
pub mod branch_identity;
pub mod ci_contract;
pub mod dispatch_pause;
pub mod dispatch_wait;
pub mod draft_publication;
pub mod driver_failure_streak;
pub mod environment_failure;
pub mod merge_ledger;
pub mod merge_mechanism;
pub mod merge_parent_signoff;
pub mod merge_queue_section;
pub mod pool_policy;
pub mod postmortem_brief;
pub mod progression;
pub mod provider_credits;
pub mod provider_requests;
pub use boss_protocol::retention_defaults;
pub mod retention_pass;
pub mod runbook;
pub mod turn_timing;
pub mod work_item_history;
pub mod worker_kind;

mod semantic_progress;
pub use semantic_progress::{
    SemanticProgressCheckpoint, SemanticToolCondition, SemanticTurnCondition, tool_condition_signal,
    turn_condition_signal,
};

/// One chore as the audit sees it: just enough to run the marker
/// matcher. The engine layer projects rows out of the `tasks` table
/// into this shape; tests construct it directly.
#[derive(Debug, Clone)]
pub struct ChoreForAudit {
    pub name: String,
    pub description: String,
}

/// A single append-only row in the `project_property_audit` table.
/// Records that `actor` changed `property` on `project_id` from
/// `old_value` to `new_value` at `changed_at` (epoch seconds, the
/// same format as `projects.updated_at`).
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ProjectPropertyAuditEntry {
    pub id: String,
    pub project_id: String,
    pub property: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub actor: String,
    pub changed_at: String,
    /// Human-readable basis for the transition. Present for `status`
    /// entries; `None` for older rows and design-doc property edits.
    pub basis: Option<String>,
}

/// One `work_runs` row, projected with just enough context to group and
/// rank it. The `work` DB layer's production mapper builds these with a
/// struct literal (every column named explicitly, per this repo's DB
/// mapper convention); tests may use the builder.
///
/// Every run is projected, whatever its execution binds to. `work_item_id`
/// is the task the spend belongs to when there is one: the execution's own
/// task, or, for a review guide execution (which binds to a source
/// comparison), the task that owns the reviewed PR. For an execution with no
/// such task (answer agent, automation triage, a guide whose owner can no
/// longer be resolved) it is the execution's raw `work_item_id` and the task
/// fields are `None`.
#[derive(Debug, Clone, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct CostRunRecord {
    pub pr_outcome: Option<String>,
    /// The review round this run belongs to (the reviewers' own round, or the
    /// round whose findings it implements). Only the report readers that
    /// resolve it set it.
    pub review_round: Option<boss_protocol::ReviewYieldPhase>,
    pub inbound_turns: Option<i64>,
    pub rounds: Option<i64>,
    pub peak_context_tokens: Option<i64>,
    pub first_call_context_tokens: Option<i64>,
    pub compactions: Option<i64>,
    pub driver: Option<String>,
    pub usage_unavailable: Option<String>,
    pub run_id: String,
    pub execution_id: String,
    pub work_item_id: String,
    /// The owning task's name; `None` when the run has no task.
    pub work_item_name: Option<String>,
    pub execution_kind: String,
    pub execution_status: String,
    pub run_status: String,
    pub created_at_epoch_s: i64,
    pub work_item_short_id: Option<i64>,
    pub model: Option<String>,
    /// The model the execution was launched with (`work_executions.model`),
    /// which names the run when the run itself recorded none.
    pub execution_model: Option<String>,
    pub reasoning: Option<String>,
    pub effort_level: Option<String>,
    /// Driver-level reasoning effort at launch (`low`/`medium`/`high`/`xhigh`/`max`
    /// or the driver's equivalent), or `"none"` when the driver has no effort
    /// knob. `None` means the launch value was not recorded.
    pub effort_value: Option<String>,
    /// Provenance of [`Self::effort_value`] (for example `effort_level`,
    /// `design_xhigh_override`, `review_profile`, `driver_default`, or
    /// `no_effort_knob`). `None` means the launch provenance was not recorded.
    pub effort_source: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub agent_active_ms: Option<i64>,
    pub started_at_epoch_s: Option<i64>,
    /// The run's pipeline stage (`filed_work`, `pre_merge_review`,
    /// `review_supervisor`, ...), when the reader that built the record
    /// resolved it. Only the family outcome read does; it needs the execution's
    /// review-batch role and its task's provenance. `None` elsewhere, where the
    /// stage is derived from `execution_kind` alone.
    pub pipeline_stage: Option<String>,
    /// Provider credits recorded for this run in a non-token unit (for example
    /// Kiro credits). `None` on token-billed runs or when no credits were
    /// recorded.
    pub provider_credits: Option<provider_credits::RunProviderCredits>,
    pub finished_at_epoch_s: Option<i64>,
    /// `work_runs.tool_calls_json`, read only for the window and top reports.
    /// `None` elsewhere and for runs that recorded no tool calls.
    pub tool_calls_json: Option<String>,
}

/// One persisted provider quota sample paired with its surrogate row id so
/// multiple readings in the same epoch second stay distinct.
#[derive(Debug, Clone, PartialEq)]
pub struct QuotaSampleRow {
    pub sample_id: i64,
    pub entry: boss_protocol::DriverQuotaEntry,
}

/// One run's cumulative token counters observed at a quota reading.
/// Stored normalized in `driver_quota_token_capture_runs` and enriched
/// with `model` and `created_at_epoch_s` from `work_runs` on read.
#[derive(Debug, Clone, PartialEq, Eq, Default, bon::Builder)]
#[builder(on(String, into))]
pub struct QuotaRunCounterSnapshot {
    pub run_id: String,
    pub model: Option<String>,
    #[builder(default)]
    pub created_at_epoch_s: i64,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub agent_active_ms: Option<i64>,
    #[builder(default)]
    pub usage_unavailable: bool,
    #[builder(default)]
    pub finished: bool,
}

impl QuotaRunCounterSnapshot {
    /// Whether all observed counter fields (including the unavailable flag)
    /// match another observation of the same run.
    pub fn counters_equal(&self, other: &Self) -> bool {
        self.input_tokens == other.input_tokens
            && self.output_tokens == other.output_tokens
            && self.cache_creation_tokens == other.cache_creation_tokens
            && self.cache_creation_5m_tokens == other.cache_creation_5m_tokens
            && self.cache_creation_1h_tokens == other.cache_creation_1h_tokens
            && self.cache_read_tokens == other.cache_read_tokens
            && self.agent_active_ms == other.agent_active_ms
            && self.usage_unavailable == other.usage_unavailable
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunCostSnapshot {
    /// A provider observation was missing or incomplete; never a zero measurement.
    pub usage_unavailable: Option<String>,
    /// Assign every persisted cost field verbatim, including NULL. Set when a
    /// transcript generation is replaced so values absent from the replay do
    /// not survive from the obsolete generation.
    #[builder(default)]
    pub full_replacement: bool,
    /// The replayed transcript contains more than one distinct model, so no
    /// single model describes the run: persisted `model` is cleared to NULL
    /// even when the run was seeded with a launch model.
    #[builder(default)]
    pub model_mixed: bool,
    pub model: Option<String>,
    pub output_tokens: Option<i64>,
    pub input_tokens: Option<i64>,
    pub cache_creation_tokens: Option<i64>,
    pub cache_read_tokens: Option<i64>,
    pub cache_creation_5m_tokens: Option<i64>,
    pub cache_creation_1h_tokens: Option<i64>,
    /// `None`: no usage observation in this snapshot. `Some(false)`: usage
    /// was observed but at least one non-zero cache write lacked a TTL split,
    /// so persisted split columns must be explicitly cleared to NULL.
    pub cache_creation_ttl_split_known: Option<bool>,
    pub rounds: Option<i64>,
    pub agent_active_ms: Option<i64>,
    /// Tokens the run's first model call sent as its prompt (fresh input, cache
    /// writes and cache reads). `None` where the transcript does not expose a
    /// single call's prompt size, never zero.
    pub first_call_context_tokens: Option<i64>,
    /// Tokens the first model call wrote to the prompt cache. `None` where the
    /// driver does not report cache writes.
    pub first_call_cache_write_tokens: Option<i64>,
    /// The largest prompt any model call sent. `None` unless every call's prompt
    /// size is known, because an unseen call could hold the peak.
    pub peak_context_tokens: Option<i64>,
    /// Context compactions the transcript records. `None` where the driver
    /// records none, which is not the same as a recorded zero.
    pub compactions: Option<i64>,
    /// Provider usage objects, keyed by provider and transcript/message identity.
    /// Preserve missing fields and provider-specific categories verbatim.
    pub provider_usage_json: Option<String>,
    /// Serialized `boss_protocol::RunToolCalls` JSON capturing per-class tool
    /// call counts, first-written result byte sizes, and poll yield / wall-clock
    /// gaps. `None` where the driver's transcript does not expose tool calls.
    pub tool_calls_json: Option<String>,
    /// Whether any non-whitespace assistant message text arrived in the run's
    /// parent transcript or ACP journal. `None` when no assistant turn activity
    /// was observed in the primary transcript (for example pre-migration rows
    /// or runs where only a usage sidecar survived).
    pub readable_text_arrived: Option<bool>,
}

/// Per-execution outcome of the startup probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunReconcileVerdict {
    /// Worker is presumed still attached; dispatch should not
    /// redispatch the work item.
    Live,
    /// Worker is presumed gone; the execution row is stale and the
    /// work item should be redispatched after the row is marked
    /// abandoned by the existing reconcile transaction.
    Dead,
    /// Insufficient signal to decide. Conservatively treated as Live
    /// at dispatch time so we don't risk a duplicate, but surfaced via
    /// `tracing::warn!` so an operator can resolve manually.
    Unknown,
}

fn default_writer_instance_id() -> String {
    boss_protocol::MAIN_COORDINATOR_INSTANCE_ID.to_owned()
}

fn is_main_writer_instance_id(instance_id: &str) -> bool {
    instance_id == boss_protocol::MAIN_COORDINATOR_INSTANCE_ID
}

/// The stored handoff record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoordinatorHandoff {
    /// Distinguishes two writes even when their timestamp and body are equal.
    #[serde(default)]
    pub write_id: String,
    pub body: String,
    /// Unix epoch seconds.
    pub written_at: i64,
    /// Spawn token of the coordinator record that was live at write time.
    /// Empty when no coordinator record existed (a handoff written from a
    /// plain terminal before any coordinator ever ran).
    pub writer_spawn_token: String,
    /// Coordinator instance id that wrote this handoff (`"main"` or `"device:<id>"`).
    #[serde(
        default = "default_writer_instance_id",
        skip_serializing_if = "is_main_writer_instance_id"
    )]
    pub writer_instance_id: String,
}

/// What the engine found when it looked for a handoff. `Missing` and
/// `Unreadable` are deliberately separate variants: "no session ever wrote
/// one" and "one was written but the engine cannot read it back" call for
/// different operator responses, and collapsing them would hide the
/// second behind the first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HandoffState {
    Present(CoordinatorHandoff),
    Missing,
    Unreadable(String),
}

impl HandoffState {
    /// Short label for the engine-audit log.
    pub fn audit_outcome(&self) -> &'static str {
        match self {
            Self::Present(_) => "present",
            Self::Missing => "missing",
            Self::Unreadable(_) => "unreadable",
        }
    }
}

/// Maximum byte length of one shared fact entry body.
pub const MAX_SHARED_FACT_BODY_BYTES: usize = 768;
/// Hard cap on active shared fact entries (calibrated >2x above the ~30-bullet baseline).
pub const MAX_ACTIVE_SHARED_FACTS: usize = 64;
/// Hard cap on aggregate body bytes across active shared facts (8 KiB).
pub const MAX_SHARED_FACTS_BODY_BYTES: usize = 8 * 1024;
/// Soft warning threshold (75% of [`MAX_ACTIVE_SHARED_FACTS`]).
pub const SHARED_FACTS_SOFT_COUNT: usize = 48;
/// Soft warning threshold (75% of [`MAX_SHARED_FACTS_BODY_BYTES`]).
pub const SHARED_FACTS_SOFT_BYTES: usize = 6 * 1024;
/// Retention window before soft-removed or expired rows are purged on write (7 days).
pub const SHARED_FACTS_GC_RETENTION_SECS: i64 = 7 * 24 * 60 * 60;
/// Age threshold after which undated active facts carry a review badge (14 days).
pub const SHARED_FACTS_REVIEW_AGE_SECS: i64 = 14 * 24 * 60 * 60;
/// Synthetic instance label recorded when an off-mode v1 write supersedes active fact rows.
pub const SHARED_FACTS_V1_SUPERSEDE_INSTANCE: &str = "v1_supersede";

/// A single row in `coordinator_shared_facts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct SharedFact {
    pub id: String,
    pub kind: boss_protocol::SharedFactKind,
    pub product_id: Option<String>,
    pub body: String,
    #[builder(default = 1)]
    pub revision: i64,
    pub updated_seq: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub created_by_instance: String,
    pub updated_by_instance: String,
    #[builder(default)]
    pub updated_by_spawn_token: String,
    pub expires_at: Option<i64>,
    pub removed_at: Option<i64>,
    pub removed_by_instance: Option<String>,
    pub removal_reason: Option<String>,
}

impl SharedFact {
    /// Returns true when the fact is soft-removed.
    pub fn is_removed(&self) -> bool {
        self.removed_at.is_some()
    }

    /// Returns true when the fact has expired as of `now_epoch_secs`.
    pub fn is_expired_at(&self, now_epoch_secs: i64) -> bool {
        self.expires_at.is_some_and(|exp| exp <= now_epoch_secs)
    }

    /// Returns true when the fact is neither removed nor expired.
    pub fn is_active_at(&self, now_epoch_secs: i64) -> bool {
        !self.is_removed() && !self.is_expired_at(now_epoch_secs)
    }

    /// Returns true when an undated active fact is at least 14 days old.
    pub fn is_stale_undated_at(&self, now_epoch_secs: i64) -> bool {
        self.is_active_at(now_epoch_secs)
            && self.expires_at.is_none()
            && now_epoch_secs.saturating_sub(self.updated_at) >= SHARED_FACTS_REVIEW_AGE_SECS
    }

    /// Convert to the wire-facing view.
    pub fn to_view(&self, now_epoch_secs: i64) -> boss_protocol::SharedFactView {
        boss_protocol::SharedFactView::builder()
            .id(self.id.clone())
            .kind(self.kind)
            .maybe_product_id(self.product_id.clone())
            .body(self.body.clone())
            .revision(self.revision)
            .updated_seq(self.updated_seq)
            .created_at(self.created_at)
            .updated_at(self.updated_at)
            .created_by_instance(self.created_by_instance.clone())
            .updated_by_instance(self.updated_by_instance.clone())
            .maybe_expires_at(self.expires_at)
            .stale_undated(self.is_stale_undated_at(now_epoch_secs))
            .build()
    }
}

/// Lifecycle state of `metadata["coordinator.handoff.v1_carryover"]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum V1CarryoverState {
    #[default]
    None,
    Active,
    Retired,
}

impl V1CarryoverState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Active => "active",
            Self::Retired => "retired",
        }
    }

    pub fn from_metadata(raw: Option<&str>) -> Self {
        match raw {
            Some("active") => Self::Active,
            Some("retired") => Self::Retired,
            _ => Self::None,
        }
    }
}

/// Stable identifier for a `v1_carryover` record, including legacy rows with empty `write_id`.
pub fn carryover_write_marker(handoff: &CoordinatorHandoff) -> String {
    if !handoff.write_id.is_empty() {
        handoff.write_id.clone()
    } else {
        format!("legacy:{}:{}", handoff.written_at, handoff.body.len())
    }
}

/// Durable cursor for one consumer (`main`, `device:<id>`, or `bg_coordinator`).
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct SharedFactCursor {
    pub consumer_id: String,
    pub spawn_token: String,
    pub last_seen_seq: i64,
    #[builder(default)]
    pub last_seen_carryover_write_id: String,
    pub last_delivered_at: i64,
}

/// Carry-over transition delivered passively on a consumer's next turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CarryoverDelta {
    Activated(CoordinatorHandoff),
    Retired { previous_write_id: String },
}

/// Pending structured handoff delta for a consumer since its durable cursor.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct StructuredHandoffDelta {
    pub spawn_token: String,
    pub baseline_seq: i64,
    pub new_seq: i64,
    pub baseline_carryover_write_id: String,
    pub new_carryover_write_id: String,
    pub delivered_at: i64,
    pub changed_facts: Vec<SharedFact>,
    pub expired_facts: Vec<SharedFact>,
    pub carryover: Option<CarryoverDelta>,
    /// The consumer's delivered state is unknown, so this delta lists everything
    /// active and replaces whatever the consumer was told before.
    #[builder(default)]
    pub full_snapshot: bool,
}

impl StructuredHandoffDelta {
    pub fn is_empty(&self) -> bool {
        self.changed_facts.is_empty() && self.expired_facts.is_empty() && self.carryover.is_none()
    }
}

/// Snapshot of structured handoff state used for start briefs and `boss handoff show`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredHandoffSnapshot {
    pub active_facts: Vec<SharedFact>,
    pub v1_carryover: Option<CoordinatorHandoff>,
    pub v1_carryover_state: V1CarryoverState,
    pub working_notes: HandoffState,
    pub current_seq: i64,
}

impl StructuredHandoffSnapshot {
    pub fn active_carryover_write_id(&self) -> String {
        match (self.v1_carryover_state, self.v1_carryover.as_ref()) {
            (V1CarryoverState::Active, Some(carryover)) => carryover_write_marker(carryover),
            _ => String::new(),
        }
    }

    pub fn active_body_bytes(&self) -> usize {
        self.active_facts.iter().map(|fact| fact.body.len()).sum()
    }
}

#[cfg(test)]
mod tests;

/// Stored measurements for one enrolled PR family.
#[derive(Debug, bon::Builder)]
#[builder(on(String, into))]
pub struct SolPrRecord {
    pub family: Option<FamilyOutcomeRecord>,
    pub arm: String,
    pub merged: bool,
    pub revisions: u64,
    pub findings: u64,
    pub runs: Vec<CostRunRecord>,
    pub first_ci: Option<bool>,
}

/// What one launched execution recorded for the experiment being read.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum RecordedLaunchArm {
    /// Launch recorded a valid arm set containing this value for the
    /// experiment (`treatment`, `control`, `stopped`, or a future arm).
    Arm(String),
    /// Launch recorded a valid arm set (`{}` or other experiments) without
    /// this experiment key.
    NotEnrolled,
    /// Launch recorded `NULL` or unreadable `experiment_arms`.
    NotRecorded,
}

/// The canonical launch-arm evidence of one PR family for one experiment.
///
/// Unlike a duration window's execution rows, `launch_arms` covers every
/// launched execution of the family up to merge, including launches before
/// the requested execution-start window. This is the input to
/// [`crate::experiment_enrolment`], so a family cannot become "enrolled" by
/// having some of its launches fall outside the read window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilyEnrolmentRecord {
    /// The chain root work item shared by the family's revisions and reviews.
    pub family_root: String,
    /// Driver of the family's first launched execution, from the family ledger.
    pub first_driver: Option<String>,
    /// What every launched execution recorded for the experiment, in launch order.
    pub launch_arms: Vec<RecordedLaunchArm>,
}

/// Later work on main that touched a merged family's files, in the same
/// repository. The two signals are independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowupSignals {
    /// A later family reverted on those files.
    pub revert: bool,
    /// A later non-revert family on those files launched a CI repair.
    pub ci_repair: bool,
}

/// Stored outcome facts for one PR family in the family outcome ledger,
/// everything `boss cost experiment` folds into per-arm figures.
///
/// A family is the chain root work item and everything under it. The ledger
/// opens at the family's first launch, so every figure here covers the family's
/// whole life up to the merge (or to now, for an open PR).
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct FamilyOutcomeRecord {
    /// Current recorded PR disposition; absent when not read or unknown.
    pub pr_outcome: Option<String>,
    /// Current product of the family root; absent when unavailable.
    pub product_id: Option<String>,
    pub product_name: Option<String>,
    /// Why this ledger family is excluded from PR outcomes (`no_pr` or `deleted`).
    pub exclusion: Option<String>,
    /// The chain root work item.
    pub family_root: String,
    /// Epoch seconds of the family's first launch (`pr_family_outcomes.opened_at`).
    pub opened_at_epoch_s: Option<i64>,
    /// Driver slug of the family's first launched execution, when it recorded
    /// one.
    pub first_driver: Option<String>,
    /// For each launched execution of the family up to merge, in no particular
    /// order: what it recorded for the experiment being read. Empty when no
    /// experiment is being read, or when no execution launched before merge.
    #[builder(default)]
    pub launch_arms: Vec<RecordedLaunchArm>,
    /// Whether at least one launched execution of the family up to merge has
    /// reached a terminal execution status. Populated for every family root
    /// (including excluded `no_pr` / `deleted` families whose run rows are not
    /// loaded) when reading experiment outcomes.
    #[builder(default)]
    pub has_terminal_execution: bool,
    /// The PR has merged.
    pub merged: bool,
    /// Epoch seconds of the family's merge (`pr_family_outcomes.merged_at`).
    pub merged_at_epoch_s: Option<i64>,
    /// The family's first published head passed (`true`) or failed (`false`)
    /// CI; `None` while that has not been observed.
    pub first_ci: Option<bool>,
    /// Epoch seconds of the first PR poll that saw the family ready for review
    /// (`pr_family_outcomes.first_green_at`): green CI on a head the family
    /// published after its first launch, root in review, no open revision, no
    /// block, mergeable PR. `None` until then, and for a family opened before
    /// the column existed.
    pub first_green_at_epoch_s: Option<i64>,
    /// Launched CI-fix loops (CI-fix revisions and `ci_remediation`
    /// executions) up to the merge (or to now, for an open PR).
    #[builder(default)]
    pub ci_fix_loops: u64,
    /// Revision work items launched up to the merge (or to now, for an open PR).
    pub revisions: u64,
    /// Pre-merge review batches started.
    pub review_batches: u64,
    /// Findings of accepted automated review verdicts before the merge.
    pub findings: u64,
    /// Informative accepted verdicts counted by the same cutoff as findings.
    #[builder(default)]
    pub accepted_reviews: u64,
    /// Informative post-merge review verdicts recorded for this family.
    #[builder(default)]
    pub post_merge_reviews: u64,
    /// Findings reported by informative post-merge review verdicts for this family.
    #[builder(default)]
    pub post_merge_findings: u64,
    /// Follow-up tasks minted by post-merge reviews.
    pub followups: u64,
    /// Post-merge follow-up tasks confirmed real (merged or accepted as done).
    #[builder(default)]
    pub post_merge_followups_confirmed: u64,
    /// Post-merge follow-up tasks rejected (archived or closed `no_changes_needed` without a PR).
    #[builder(default)]
    pub post_merge_followups_rejected: u64,
    /// High and critical findings of the family's post-merge review. `None`
    /// when no post-merge verdict is readable, and when no experiment is read.
    pub post_merge_high_findings: Option<u64>,
    /// What later families did to this one's files within seven days of its
    /// merge. `None` while unmerged, while that window is open, when the changed
    /// files or repository are unknown, and when no experiment is read.
    pub followup: Option<FollowupSignals>,
    /// Every recorded run of the family up to the merge (or up to now for an
    /// open family when reading an experiment). Empty for an open family when
    /// no experiment is selected.
    pub runs: Vec<CostRunRecord>,
    /// Post-merge review runs recorded after the family's merge, kept separate
    /// from [`Self::runs`] so per-merged-family figures still stop at the merge
    /// while post-merge experiments can qualify families and compute per-run
    /// stage figures.
    #[builder(default)]
    pub post_merge_runs: Vec<CostRunRecord>,
    /// Per-run experiment predicate matches recorded at launch
    /// (`work_runs.experiment_matches`), keyed by `run_id`. Absent for runs
    /// with NULL or unreadable `experiment_matches`; empty `Vec` when
    /// evaluated at launch and none matched.
    #[builder(default)]
    pub run_experiment_matches: std::collections::BTreeMap<String, Vec<String>>,
    /// Measured token totals of CI-fix revision runs and `ci_remediation`
    /// executions up to the merge (or to now for an open PR).
    #[builder(default)]
    pub ci_fix_run_tokens: Vec<i64>,
    /// Elapsed milliseconds of countable completed CI repairs.
    #[builder(default)]
    pub ci_fix_run_wall_ms: Vec<i64>,
    /// Pushed code repairs whose first terminal CI result was green.
    #[builder(default)]
    pub ci_fix_succeeded: u64,
    /// Repairs with a measured next-CI result (green-rate denominator).
    #[builder(default)]
    pub ci_fix_attempts: u64,
    /// Repair diffs measured as suppression-only changes.
    #[builder(default)]
    pub ci_fix_bandaid_detected: u64,
    /// Repair diffs with a known suppression classification (rate denominator).
    #[builder(default)]
    pub ci_fix_bandaid_measured: u64,
    /// Repair diffs whose suppression classification could not be measured.
    #[builder(default)]
    pub ci_fix_bandaid_unavailable: u64,
    /// Pushed repairs without an observed terminal next-CI result.
    #[builder(default)]
    pub ci_fix_unobserved: u64,
    /// Retrigger attempts excluded from code-repair outcomes.
    #[builder(default)]
    pub ci_fix_retriggers: u64,
    /// Rebase-only attempts excluded from code-repair outcomes.
    #[builder(default)]
    pub ci_fix_rebases: u64,
    /// Attempts without a repair push, excluded from code-repair outcomes.
    #[builder(default)]
    pub ci_fix_no_push: u64,
    /// Attempts launched in treatment with an immutable fallback snapshot.
    #[builder(default)]
    pub ci_fix_fallbacks: u64,
    /// Launch-time counterfactual eligibility, independent of arm. Missing
    /// entries predate this measurement and must remain unknown.
    #[builder(default)]
    pub run_investigation_routing_qualification: std::collections::BTreeMap<String, bool>,
}

#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct Host {
    pub id: String,
    pub ssh_target: Option<String>,
    pub pool_size: i64,
    pub enabled: bool,
    /// Epoch-seconds string of the most recent contact *attempt* with
    /// this host (success or failure) — either a dispatch-time cube
    /// invocation or the registration-time wrapper push. `None` when
    /// the host has never been contacted.
    pub last_seen_at: Option<String>,
    pub last_error_text: Option<String>,
    /// Consecutive dispatch-time cube invocations that have failed on
    /// this host, reset to 0 on any success. See
    /// `HOST_HEALTH_FAILURE_THRESHOLD` / `WorkDb::record_host_dispatch_failure`.
    pub consecutive_failures: i64,
    pub created_at: String,
}

pub mod audit_text;

/// A run and its recorded launch eligibility, independent of PR publication.
#[derive(Debug, Clone)]
pub struct ExperimentEventRecord {
    pub run: CostRunRecord,
    pub arm: Option<String>,
    pub experiment_matches: Option<Vec<String>>,
    pub investigation_routing: Option<bool>,
}

/// One task an automation is already tracking, as shown to its triage
/// agent in `boss_engine::automation_triage::render_triage_preamble`.
///
/// Deliberately minimal: the agent needs to recognise "I was about to
/// file this" and cite the existing row, nothing more. Full task bodies
/// would crowd out the standing instruction the agent is there to act on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutomationSiblingTask {
    /// Friendly `T<n>` number — what the agent cites in its skip marker.
    pub short_id: i64,
    pub name: String,
    /// Raw status string (`todo`, `active`, `in_review`, `done`, …), so
    /// the agent can tell "someone is on it" from "this was fixed and
    /// has come back".
    pub status: String,
    /// Present once a worker has opened a PR — the strongest signal that
    /// the finding is genuinely in hand.
    pub pr_url: Option<String>,
}
