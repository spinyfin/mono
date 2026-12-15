//! Stored candidate work and its immutable origin links.

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CandidateDetails {
    pub age_seconds: u64,
    #[serde(flatten)]
    pub candidate: CandidateTask,
    pub origins: Vec<CandidateOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateOrigin {
    pub source_key: String,
    pub work_item_id: String,
    pub chain_root_id: String,
    pub created_at: String,
    pub rationale: String,
    pub pr_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CandidateTask {
    pub id: String,
    pub product_id: String,
    pub project_id: Option<String>,
    pub created_at: String,
    pub description: String,
    pub name: String,
    pub rationale: String,
    pub state: String,
    pub updated_at: String,
    pub accepted_task_id: Option<String>,
    /// Set when automatically closed; independent of owner review and suppression.
    pub closure_reason: Option<String>,
    pub duplicate_task_id: Option<String>,
    pub effort: Option<String>,
    pub rejected_at: Option<String>,
    pub rejection_reason: Option<String>,
    pub work_kind: Option<String>,
    /// True once the owner has made a final decision (accept, reject, or restore),
    /// preventing background-coordinator re-review.
    #[serde(default)]
    #[builder(default)]
    pub owner_final: bool,
}
