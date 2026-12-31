//! Owned snapshot values read from `work-db` for pure work-item history
//! assembly in `boss-work-item-history`.

use boss_protocol::WorkProvenance;

use crate::CostRunRecord;

/// Audit basis recorded when a review-guide start failure is stamped on the
/// owning item without moving its status. The writer in `work-db` and the
/// Activity feed's failure filter in `boss-work-item-history` both use it.
pub const GUIDE_DISPATCH_FAILED_BASIS: &str = "stamp_dispatch_failed_preserving_status";

/// Audit basis recorded when a `pr_review` execution fails before start and
/// stamps `dispatch_failed_reason` on its PR-bound owning item.
pub const PR_REVIEW_DISPATCH_FAILED_BASIS: &str = "pr_review_dispatch_failed";

/// Audit basis of the status write made when a run starts.
pub const START_EXECUTION_RUN_BASIS: &str = "start_execution_run_on_host_with_tmux_hosting";

/// Recorded in `reason_code` and `basis` for a write that reached the ledger
/// without going through a status-audit helper. Schema triggers write this
/// literal; Activity must not treat it as the coordinator acting.
pub const UNATTRIBUTED_WRITE: &str = "unattributed_write";

pub const QUESTION_CARD_SCOPE_GATE_PREFIX: &str = "pr_review:scope:";

pub const QUESTION_CARD_MERGE_DECISION_PREFIX: &str = "merge_intent:decision:";

/// The work item a question-only card was raised about, as recorded in the
/// card's `created_via`. `None` for any other provenance.
pub fn question_card_owner_id(created_via: &str) -> Option<&str> {
    let owner = if let Some(rest) = created_via.strip_prefix(QUESTION_CARD_SCOPE_GATE_PREFIX) {
        rest.rsplit_once(':')?.0
    } else {
        created_via
            .strip_prefix(QUESTION_CARD_MERGE_DECISION_PREFIX)?
            .split(':')
            .next()?
    };
    (!owner.is_empty()).then_some(owner)
}

pub const QUESTION_CARD_ARCHIVE_ANSWERED_CAUSE: &str = "operator_question_archive";

pub const QUESTION_CARD_ARCHIVE_WITHDRAWN_CAUSE: &str = "operator_question_dismissed";

pub const QUESTION_CARD_ARCHIVE_RETIRED_CAUSE: &str = "merge_intent_decision_retired";

pub const QUESTION_CARD_ARCHIVE_SUPERSEDED_CAUSE: &str = "merge_intent_decision_superseded";

pub const SCOPE_GATE_CHOICE_IN_SCOPE: &str = "In scope: add to a revision";

pub const SCOPE_GATE_CHOICE_OUT_OF_SCOPE: &str = "Out of scope: drop";

pub const SCOPE_GATE_CHOICE_FOLLOW_UP: &str = "Separate work: propose a follow-up";

/// Complete raw database snapshot for one work item's revision family and
/// bound PR. All timestamp fields remain in their stored string form so the
/// pure assembly crate can normalize them uniformly and treat missing or
/// malformed legacy values as unknown without fabricating timestamps.
#[derive(Debug, Clone, Default, PartialEq, bon::Builder)]
#[builder(on(String, into))]
pub struct WorkItemHistorySnapshot {
    pub requested_work_item_id: String,
    pub root: HistoryTaskRecord,
    pub origin: Option<HistoryTaskRecord>,
    pub pr_title: Option<String>,
    #[builder(default)]
    pub revisions: Vec<HistoryTaskRecord>,
    pub source_automation_name: Option<String>,
    #[builder(default)]
    pub executions: Vec<HistoryExecutionRecord>,
    #[builder(default)]
    pub runs: Vec<HistoryRunRecord>,
    #[builder(default)]
    pub audit_rows: Vec<HistoryAuditRow>,
    #[builder(default)]
    pub review_verdicts: Vec<HistoryReviewVerdictRecord>,
    #[builder(default)]
    pub guide_versions: Vec<HistoryGuideVersionRecord>,
    #[builder(default)]
    pub guide_failed_attempts: Vec<HistoryGuideFailedAttemptRecord>,
    #[builder(default)]
    pub operator_questions: Vec<HistoryOperatorQuestionRecord>,
    #[builder(default)]
    pub attention_items: Vec<HistoryAttentionItemRecord>,
    #[builder(default)]
    pub attention_groups: Vec<HistoryAttentionGroupRecord>,
    #[builder(default)]
    pub decisions: Vec<HistoryDecisionRecord>,
    pub pr_family_opened_at: Option<String>,
    #[builder(default)]
    pub cost_records: Vec<CostRunRecord>,
    #[builder(default)]
    pub cost_revisions_included: u32,
}

/// One run of an execution that can put a character on an Activity entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityRunRecord {
    pub persona: String,
    pub agent_type: Option<String>,
    /// Epoch seconds when the run was created.
    pub created_at: i64,
    /// Epoch seconds of the Started entry this run belongs to. Usually this
    /// is `created_at`; a run that replaced a launch deferred before reaching
    /// a worker carries the first cancelled attempt's `created_at`, so the
    /// Started row written for that attempt can still find its worker.
    pub started_at: i64,
    pub source: boss_protocol::ActivityActorRun,
}

/// A run of an execution that worked on a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityPrRun {
    pub pr_url: String,
    pub run: ActivityRunRecord,
}

/// One run of a review-batch member. The list these sit in holds all launched
/// runs of every attempt, newest attempt first within a batch and role, so
/// the reader must pick the run that was current at the time it is showing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityReviewRun {
    pub batch_id: String,
    pub role: String,
    pub reported: bool,
    pub run: ActivityRunRecord,
}

/// A work item filed by a coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityCoordinatorCreation {
    pub work_item_id: String,
    /// The background coordinator, not the one in the chat.
    pub background: bool,
}

/// A run that a coordinator's explicit start request caused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivityCoordinatorStart {
    pub run_id: String,
    /// The background coordinator, not the one in the chat.
    pub background: bool,
}

/// What the database records about who was behind a page of Activity rows.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ActivityActorFacts {
    /// Runs of the items that a page shows as started. A replacement for a
    /// deferred pre-launch attempt carries that attempt's `started_at`.
    pub started_runs: Vec<ActivityRunRecord>,
    /// Oldest run first.
    pub pr_runs: Vec<ActivityPrRun>,
    pub review_runs: Vec<ActivityReviewRun>,
    /// Work items whose recorded creator is either coordinator.
    pub coordinator_created: Vec<ActivityCoordinatorCreation>,
    /// Those of `started_runs` that a coordinator asked for.
    pub coordinator_started: Vec<ActivityCoordinatorStart>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryTaskRecord {
    pub id: String,
    pub short_id: Option<i64>,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub blocked_reason: Option<String>,
    pub parent_task_id: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub completed_at: Option<String>,
    pub revision_delivered_at: Option<String>,
    pub deleted_at: Option<String>,
    pub archived_at: Option<String>,
    pub archived_by: Option<String>,
    pub archived_reason: Option<String>,
    pub created_via: String,
    pub pr_url: Option<String>,
    pub pr_head_sha: Option<String>,
    pub ci_required_state: Option<String>,
    pub ci_required_detail: Option<String>,
    pub external_ref_kind: Option<String>,
    pub external_ref_canonical_id: Option<String>,
    pub external_ref_raw: Option<String>,
    pub external_ref_web_url: Option<String>,
    pub external_ref_upstream_title: Option<String>,
    pub origin_task_short_id: Option<i64>,
    pub origin_pr_number: Option<i64>,
    pub source_automation_id: Option<String>,
    pub doc_path: Option<String>,
    pub doc_repo_remote_url: Option<String>,
    pub doc_branch: Option<String>,
    /// Activity-feed context. Per-item history leaves these unset.
    pub product_id: Option<String>,
    pub product_name: Option<String>,
    pub product_slug: Option<String>,
    pub source_automation_name: Option<String>,
    /// Engine-assembled creation provenance, when recorded. History and feed
    /// wording read this instead of guessing from `created_via`.
    pub provenance: Option<Box<WorkProvenance>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryExecutionRecord {
    pub id: String,
    pub work_item_id: String,
    pub owner_task_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub driver: Option<String>,
    pub model: Option<String>,
    pub run_done_outcome: Option<String>,
    pub terminal_cause: Option<String>,
    pub last_error: Option<String>,
    pub pr_url: Option<String>,
    pub pr_head_before: Option<String>,
    pub pr_head_after: Option<String>,
    pub revision_stop_contributed_head: Option<String>,
    pub pr_head_recorded_at: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Last driver-event time recorded on the stale-reap guardrail, when this
    /// execution was reaped as a stale idle worker.
    pub stale_reap_last_progress_at: Option<String>,
    pub stale_reap_threshold_secs: Option<i64>,
    pub stale_reap_path: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryRunRecord {
    pub id: String,
    pub execution_id: String,
    pub work_item_id: String,
    pub execution_kind: String,
    pub status: String,
    pub driver: Option<String>,
    pub model: Option<String>,
    pub error_text: Option<String>,
    pub result_summary: Option<String>,
    pub transcript_path: Option<String>,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    /// Durable last driver-event time (`work_runs.semantic_progress_at`).
    pub semantic_progress_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryAuditRow {
    pub id: i64,
    pub work_item_id: String,
    pub property: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub actor: String,
    pub changed_at: String,
    pub basis: String,
    #[builder(default)]
    pub age_is_lower_bound: bool,
    pub reason_code: Option<String>,
    pub detail: Option<String>,
    pub operation_id: Option<String>,
    pub execution_id: Option<String>,
    pub failure_error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryReviewVerdictRecord {
    pub id: String,
    pub execution_id: String,
    pub work_item_id: String,
    pub batch_id: Option<String>,
    pub head_sha: Option<String>,
    #[builder(default)]
    pub findings_count: i64,
    #[builder(default)]
    pub revision_warranted: bool,
    pub gate_outcome: String,
    pub revision_task_id: Option<String>,
    pub reviewer_role: Option<String>,
    pub reviewer_driver: Option<String>,
    pub reviewer_model: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryGuideVersionRecord {
    pub id: String,
    pub series_id: String,
    pub comparison_id: String,
    pub attempt_id: String,
    pub pr_url: String,
    pub head_sha: Option<String>,
    pub driver: Option<String>,
    pub model: Option<String>,
    pub execution_id: Option<String>,
    pub prompt_version: String,
    pub generated_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryGuideFailedAttemptRecord {
    pub id: String,
    pub series_id: String,
    pub comparison_id: String,
    pub pr_url: String,
    pub head_sha: Option<String>,
    pub driver: Option<String>,
    pub model: Option<String>,
    pub execution_id: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub finished_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryOperatorQuestionRecord {
    pub id: String,
    pub work_item_id: String,
    pub execution_id: Option<String>,
    pub status: String,
    pub question_json: String,
    pub answer_json: Option<String>,
    pub answered_by: Option<String>,
    pub withdrawn_reason: Option<String>,
    pub withdrawn_at: Option<String>,
    pub created_at: String,
    pub answered_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryAttentionItemRecord {
    pub id: String,
    pub work_item_id: String,
    pub execution_id: Option<String>,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub converted_task_id: Option<String>,
    pub created_at: String,
    pub resolved_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryAttentionGroupRecord {
    pub id: String,
    pub short_id: Option<i64>,
    pub work_item_id: String,
    pub kind: String,
    pub state: String,
    #[builder(default)]
    pub member_count: i64,
    #[builder(default)]
    pub answered_count: i64,
    pub dismissed_reason: Option<String>,
    pub produced_artifact_kind: Option<String>,
    pub produced_artifact_ref: Option<String>,
    pub created_at: String,
    pub actioned_at: Option<String>,
    pub dismissed_at: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct HistoryDecisionRecord {
    pub id: String,
    pub short_id: Option<i64>,
    pub work_item_id: String,
    pub source: String,
    pub kind: String,
    pub status: String,
    pub title: String,
    pub actor: Option<String>,
    pub detail: Option<String>,
    pub created_at: String,
    pub answered_at: Option<String>,
}

/// Raw inputs for one Activity-feed page. `rows` is the bounded ledger window
/// (newest first); `context_rows` adds the relevant history of the work-item
/// families those rows belong to, so grouping is independent of where a page
/// boundary falls. `scan_first_id`/`scan_last_id` delimit the window that
/// produced `next_cursor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ActivityFeedSnapshot {
    #[builder(default)]
    pub rows: Vec<HistoryAuditRow>,
    #[builder(default)]
    pub context_rows: Vec<HistoryAuditRow>,
    #[builder(default)]
    pub tasks: Vec<HistoryTaskRecord>,
    #[builder(default)]
    pub operator_questions: Vec<HistoryOperatorQuestionRecord>,
    pub scan_first_id: Option<i64>,
    pub scan_last_id: Option<i64>,
    pub next_cursor: Option<i64>,
}
