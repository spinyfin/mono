//! The specific root trigger that caused a work item to be created.
//!
//! Recorded once, in the creating transaction, for tasks, chores, revisions,
//! investigations and projects. References are ids or `(repo, path, ref)`;
//! content is never copied. The variant docs name the creation paths (relative
//! to `tools/boss/engine/`) each variant covers.

use serde::{Deserialize, Serialize};

/// A pull request reference. Any subset may be known.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerPullRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    /// `owner/repo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
}

/// A document in a repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_remote_url: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
}

/// A CI build reference.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerCiBuild {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub number: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Which part of an over-limit or prerequisite split a row is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerSplitStep {
    /// First PR of a change that exceeded the file-count limit.
    FileLimitSplit,
    /// Prerequisite task the original work waits on.
    Prerequisite,
    /// Revision that continues the original work after the split.
    Continuation,
}

/// Why a work item exists.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CreationTrigger {
    /// Direct request from the CLI, app, coordinator or a worker:
    /// `app/src/app/work_items.rs` `handle_create_task`, `handle_create_chore`,
    /// `handle_create_many_tasks`, `handle_create_many_chores`,
    /// `handle_create_revision`; `rpc-work-catalog/src/projects.rs` `handle_create_project`.
    DirectRequest { actor: String, created_via: String },
    /// Materialization of an approved, stored design plan:
    /// `core/src/materializer.rs` `insert_proposed_task`, driven by
    /// `core/src/populator.rs` `apply_and_stage`. Stored plan fields:
    /// `work-db/src/project_plans.rs`.
    ApprovedDesignPlan {
        design_task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_proposal_id: Option<String>,
        /// The plan's `reviewed_by`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved_by: Option<String>,
        /// The plan's `reviewed_at`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        design_doc: Option<TriggerDoc>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        planner_run_id: Option<String>,
    },
    /// Stored plan materialized with plan review disabled, without claiming
    /// that the plan was approved: `core/src/populator.rs`.
    StoredDesignPlan {
        design_task_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan_proposal_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        design_doc: Option<TriggerDoc>,
        planner_run_id: String,
    },
    /// Design-doc planner used when there is no stored approved plan:
    /// `core/src/materializer.rs` `insert_proposed_task`.
    DesignPlanner {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        design_task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        planner_run_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        design_doc: Option<TriggerDoc>,
    },
    /// Design task seeded with a new project:
    /// `work-db/src/revision_helpers.rs` `insert_design_task_for_project_in_tx`.
    ProjectDesignSeed { project_id: String },
    /// Design task seeded to recover a project that has no submitted plan:
    /// `work-db/src/project_plan_recovery.rs` `request_project_plan_worker`.
    ProjectPlanRecovery { project_id: String },
    /// `work-db/src/design_postmortem.rs` `insert_design_postmortem_in_tx`,
    /// `work-db/src/project_postmortem.rs` `start_postmortem`.
    DesignPostmortem { project_id: String },
    /// `completion/src/postmortem_followups.rs` `reconcile_postmortem_followups`.
    PostmortemFollowup {
        postmortem_task_id: String,
        project_id: String,
    },
    /// `work-db/src/automations.rs` `create_automation_task`.
    AutomationRun { automation_id: String },
    /// Conflict revision: `core/src/conflict_watch.rs`
    /// `spawn_conflict_revision_after_ladder`, and the port revision in
    /// `work-db/src/conflict/conflict_mismatch.rs` `answer_in_tx`.
    MergeConflict {
        pr: TriggerPullRequest,
        conflict_attempt_id: String,
    },
    /// CI-failure fix revision: `merge-poller/src/ci_watch.rs` `maybe_spawn_ci_revision`.
    CiFailure {
        pr: TriggerPullRequest,
        remediation_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        head_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        build: Option<TriggerCiBuild>,
    },
    /// PR-review findings revision and post-merge findings chore:
    /// `work-db/src/review/review_findings_followup.rs`
    /// `insert_review_findings_followup`.
    ReviewFindings {
        pr: TriggerPullRequest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_batch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_id: Option<String>,
        /// The review run that reported the findings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_run_id: Option<String>,
        #[serde(default)]
        post_merge: bool,
    },
    /// Review scope-gate decision chore or revision:
    /// `work-db/src/review/review_scope_gate.rs`
    /// `raise_review_scope_gate_decision`, `materialize_held_scope_findings`.
    ReviewScopeGate {
        pr: TriggerPullRequest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        review_batch_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_id: Option<String>,
    },
    /// Accepted worker follow-up proposal (project, chore, task or revision):
    /// `work-db/src/attentions.rs` `create_followup_task_for_member_in_tx`,
    /// `work-db/src/followup_shape.rs` `create_project_seed`.
    WorkerFollowupProposal {
        proposal_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_work_item_id: Option<String>,
    },
    /// Answered question group that creates follow-on work:
    /// `work-db/src/attentions.rs` `action_question_group`,
    /// `insert_seeded_design_task_in_tx`.
    AnsweredQuestionGroup { attention_group_id: String },
    /// Accepted background-coordinator candidate:
    /// `work-db/src/candidate_decisions.rs`
    /// `create_task_from_candidate_in_transaction`.
    CoordinatorCandidate { candidate_id: String },
    /// Gatekeeper Boss-bug chore, follow-up chore or task, and revision:
    /// `work-db/src/gatekeeper_bugs.rs` `gatekeeper_boss_bug`,
    /// `work-db/src/gatekeeper_mutations.rs` `apply_gatekeeper_mutation`.
    GatekeeperAction { gatekeeper_event_id: String },
    /// Revision preserved as a standalone chore after its parent PR merged:
    /// `work-db/src/chain_helpers.rs` `resolve_revision_on_parent_close`.
    PreservedRevision { revision_id: String, chain_root_id: String },
    /// Standing merge request that needs owner confirmation:
    /// `work-db/src/merge/merge_intent_decision.rs`
    /// `hold_merge_intent_for_owner_decision_inner`.
    StandingMergeRequest { pr: TriggerPullRequest },
    /// Deferred-scope chore and remaining-scope revision:
    /// `work-db/src/deferred_scope.rs` `create_followup_in_tx`,
    /// `create_followup_in_tx_with_start`;
    /// `work-db/src/deferred_scope_owner_gate.rs` `answer_in_tx`.
    DeferredScope {
        origin_work_item_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_id: Option<String>,
    },
    /// Over-limit file split, prerequisite task and split continuation
    /// revision: `work-db/src/prerequisite_question.rs` `approve_in_tx`,
    /// `auto_apply_over_limit_split_in_tx`,
    /// `enact_coordinator_over_limit_split_in_tx`.
    PrerequisiteSplit {
        step: TriggerSplitStep,
        origin_work_item_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        proposal_id: Option<String>,
    },
    /// Review-guide comment and doc comment revision or chore:
    /// `work-db/src/guide_feedback.rs` `revise_guide_pr_with_approval`,
    /// `work-db/src/revise_doc.rs` `revise_doc_as_actor`,
    /// `create_doc_comment_chore`.
    CommentFeedback {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        comment_series_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        artifact_id: Option<String>,
    },
    /// Progression rebase, precursor and redispatch:
    /// `work-db/src/progression/progression_supersede.rs` `apply`,
    /// `work-db/src/progression/progression_verb_effects.rs` `revise`,
    /// `precursor`, `restart_item_inner`.
    Progression {
        action: String,
        source_work_item_id: String,
    },
    /// `work-db/src/create_entities.rs` `flag_cleanup_task`.
    FlagCleanup { flag: String },
    /// `core/src/external_tracker/reconcile/logic.rs` `import_new`.
    ExternalTrackerImport {
        tracker_kind: String,
        canonical_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
    },
    /// Idea graduated to a chore or project: `work-db/src/ideas.rs`
    /// `graduate_idea_as_actor_with_provenance`.
    IdeaGraduation { idea_id: String },
}

impl CreationTrigger {
    /// The serialized `kind` tag.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::DirectRequest { .. } => "direct_request",
            Self::ApprovedDesignPlan { .. } => "approved_design_plan",
            Self::StoredDesignPlan { .. } => "stored_design_plan",
            Self::DesignPlanner { .. } => "design_planner",
            Self::ProjectDesignSeed { .. } => "project_design_seed",
            Self::ProjectPlanRecovery { .. } => "project_plan_recovery",
            Self::DesignPostmortem { .. } => "design_postmortem",
            Self::PostmortemFollowup { .. } => "postmortem_followup",
            Self::AutomationRun { .. } => "automation_run",
            Self::MergeConflict { .. } => "merge_conflict",
            Self::CiFailure { .. } => "ci_failure",
            Self::ReviewFindings { .. } => "review_findings",
            Self::ReviewScopeGate { .. } => "review_scope_gate",
            Self::WorkerFollowupProposal { .. } => "worker_followup_proposal",
            Self::AnsweredQuestionGroup { .. } => "answered_question_group",
            Self::CoordinatorCandidate { .. } => "coordinator_candidate",
            Self::GatekeeperAction { .. } => "gatekeeper_action",
            Self::PreservedRevision { .. } => "preserved_revision",
            Self::StandingMergeRequest { .. } => "standing_merge_request",
            Self::DeferredScope { .. } => "deferred_scope",
            Self::PrerequisiteSplit { .. } => "prerequisite_split",
            Self::CommentFeedback { .. } => "comment_feedback",
            Self::Progression { .. } => "progression",
            Self::FlagCleanup { .. } => "flag_cleanup",
            Self::ExternalTrackerImport { .. } => "external_tracker_import",
            Self::IdeaGraduation { .. } => "idea_graduation",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creation_trigger_round_trips_with_a_matching_kind_tag() {
        let triggers = [
            CreationTrigger::ApprovedDesignPlan {
                design_task_id: "task_1".into(),
                plan_proposal_id: Some("prop_1".into()),
                approved_by: Some("bg_coordinator".into()),
                approved_at: Some("1765740000".into()),
                design_doc: Some(TriggerDoc {
                    repo_remote_url: Some("https://github.com/acme/widget".into()),
                    path: "docs/design.md".into(),
                    git_ref: Some("main".into()),
                }),
                planner_run_id: None,
            },
            CreationTrigger::CiFailure {
                pr: TriggerPullRequest {
                    number: Some(7),
                    ..Default::default()
                },
                remediation_id: "cir_1".into(),
                head_sha: Some("abc".into()),
                build: Some(TriggerCiBuild {
                    number: Some(12),
                    url: None,
                }),
            },
            CreationTrigger::PrerequisiteSplit {
                step: TriggerSplitStep::Continuation,
                origin_work_item_id: "task_2".into(),
                proposal_id: None,
            },
        ];
        for trigger in triggers {
            let value = serde_json::to_value(&trigger).unwrap();
            assert_eq!(value["kind"], trigger.kind());
            assert_eq!(serde_json::from_value::<CreationTrigger>(value).unwrap(), trigger);
        }
    }
}
