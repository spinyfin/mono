//! Optional identity of the design plan a person reviewed when they clicked Merge.

use serde::{Deserialize, Serialize};

/// Identity of the design plan shown when Merge was clicked.
///
/// Carried on [`crate::FrontendRequest::MergeWhenReady`] so later work can bind
/// the click to the plan the person actually saw. Merge authorization does not
/// read this yet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DesignPlanMergeConsent {
    /// Worker proposal id of the reviewed plan.
    pub proposal_id: String,
    /// Pull request the consent was recorded against.
    pub pr_url: String,
    /// Head SHA that was on screen when the person reviewed the plan.
    pub reviewed_head_sha: String,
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
