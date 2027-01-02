//! Design-plan signoff through Merge: the disclosures a person reviews, the
//! identity their click carries, and the approval recorded for it.

use serde::{Deserialize, Serialize};

/// Identity of the design plan shown when Merge was clicked.
///
/// Carried on [`crate::FrontendRequest::MergeWhenReady`]. When the design plan
/// awaits signoff, the engine refuses a click whose identity is missing or no
/// longer matches the stored plan and reviewed head.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DesignPlanMergeConsent {
    /// Worker proposal id of the reviewed plan.
    pub proposal_id: String,
    /// Pull request the consent was recorded against.
    pub pr_url: String,
    /// Head SHA that was on screen when the person reviewed the plan.
    pub reviewed_head_sha: String,
}

/// Structured plan-size and verbatim `## Scope vs. the ask` disclosures
/// cleared by editorial review to be approved through the owner's deliberate
/// Merge action in Review on the exact reviewed PR head and plan.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProjectPlanMergeDisclosures {
    pub proposal_id: String,
    pub reviewed_pr_url: String,
    pub reviewed_pr_head_sha: String,
    #[serde(default)]
    #[builder(default)]
    pub size_signoff_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_note: Option<String>,
    pub in_scope_entry_count: usize,
    #[serde(default)]
    #[builder(default)]
    pub deferred_entry_count: usize,
    pub estimated_changed_files: usize,
    pub estimated_changed_lines: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub scope_decisions: Vec<String>,
}

/// Deliberate human Merge decision bound to one exact project-plan submission
/// and one exact reviewed design-PR head commit.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct ProjectPlanMergeApproval {
    pub approved_proposal_id: String,
    pub approved_pr_url: String,
    pub approved_head_sha: String,
    pub approved_at: String,
    pub approved_by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<String>,
}

/// User-facing state of a design PR's plan size and scope signoff in Review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesignPlanMergeSignoffState {
    PendingMerge,
    MergeRequested,
    StaleHead,
    Approved,
}

impl DesignPlanMergeSignoffState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::PendingMerge => "pending_merge",
            Self::MergeRequested => "merge_requested",
            Self::StaleHead => "stale_head",
            Self::Approved => "approved",
        }
    }
}

/// A required manual setup step shown in the design plan approval view so the
/// owner can review or remove it before approving the plan.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct DesignPlanHumanStep {
    pub title: String,
    pub action: String,
    pub why_required: String,
    pub why_human: String,
    pub done_when: String,
}

/// Engine-computed disclosure card projected onto a design [`crate::Task`]
/// so Review surfaces display plan size, verbatim scope decisions, and what
/// Merge approves before the user acts.
#[derive(bon::Builder, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[builder(on(String, into))]
pub struct DesignPlanMergeSignoff {
    pub state: DesignPlanMergeSignoffState,
    /// Immutable proposal id of the stored plan these disclosures describe.
    pub proposal_id: String,
    /// Canonical PR URL the disclosures were reviewed against.
    pub reviewed_pr_url: String,
    pub reviewed_pr_head_sha: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_pr_head_sha: Option<String>,
    pub in_scope_entry_count: usize,
    #[serde(default)]
    #[builder(default)]
    pub deferred_entry_count: usize,
    pub estimated_changed_files: usize,
    pub estimated_changed_lines: usize,
    #[serde(default)]
    #[builder(default)]
    pub size_signoff_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_note: Option<String>,
    pub size_summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub scope_decisions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub human_steps: Vec<DesignPlanHumanStep>,
    pub approval_statement: String,
    #[serde(default)]
    #[builder(default)]
    pub blocks_merge: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_blocked_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_when_ready_deserializes_when_design_plan_consent_is_omitted() {
        let json = serde_json::json!({
            "type": "merge_when_ready",
            "work_item_id": "task_1",
        });
        let crate::FrontendRequest::MergeWhenReady {
            work_item_id,
            confirmed_revisions,
            design_plan_consent,
        } = serde_json::from_value(json).unwrap()
        else {
            panic!("wrong request");
        };
        assert_eq!(work_item_id, "task_1");
        assert!(confirmed_revisions.is_empty());
        assert_eq!(design_plan_consent, None);
    }

    #[test]
    fn merge_when_ready_round_trips_design_plan_consent() {
        let consent = DesignPlanMergeConsent {
            proposal_id: "prp_1".into(),
            pr_url: "https://github.com/o/r/pull/1".into(),
            reviewed_head_sha: "abc123".into(),
        };
        let request = crate::FrontendRequest::MergeWhenReady {
            work_item_id: "task_1".into(),
            confirmed_revisions: vec![],
            design_plan_consent: Some(consent.clone()),
        };
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["type"], "merge_when_ready");
        assert_eq!(encoded["design_plan_consent"]["proposal_id"], "prp_1");
        assert_eq!(
            encoded["design_plan_consent"]["pr_url"],
            "https://github.com/o/r/pull/1"
        );
        assert_eq!(encoded["design_plan_consent"]["reviewed_head_sha"], "abc123");
        let crate::FrontendRequest::MergeWhenReady {
            work_item_id,
            confirmed_revisions,
            design_plan_consent,
        } = serde_json::from_value(encoded).unwrap()
        else {
            panic!("wrong request");
        };
        assert_eq!(work_item_id, "task_1");
        assert!(confirmed_revisions.is_empty());
        assert_eq!(design_plan_consent, Some(consent));
    }
}
