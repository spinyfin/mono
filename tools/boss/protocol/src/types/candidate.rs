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

/// Choices on the card that asks what becomes of work left out of a PR. The
/// third choice is the existing "Fix in this PR".
pub const LEFT_OUT_FILE: &str = "Leave out and file follow-up";
pub const LEFT_OUT_DROP: &str = "Leave out and drop it";

/// What a left-out item should become. The worker proposes it, the background
/// coordinator confirms or corrects it, and the owner decides.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProposedOutcome {
    /// File follow-up work, one task per part, each blocking the next.
    File { parts: Vec<FollowupPart> },
    /// Do not do the work.
    Drop { reason: String },
}

/// One follow-up task of a filed outcome.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowupPart {
    pub title: String,
    /// A brief a worker can execute without any other context.
    pub brief: String,
    /// False when this part is estimated to need more than one PR.
    #[serde(default = "super::common::default_true")]
    pub fits_one_pr: bool,
}

impl ProposedOutcome {
    /// Most parts one item may be split into.
    pub const MAX_PARTS: usize = 8;

    /// Refuse an outcome a card could not name or a worker could not execute.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::File { parts } => {
                if parts.is_empty() || parts.len() > Self::MAX_PARTS {
                    return Err(format!("file needs 1 to {} parts", Self::MAX_PARTS));
                }
                for part in parts {
                    let title = part.title.trim();
                    if title.is_empty() || title.contains('\n') {
                        return Err("each follow-up needs a one-line title".into());
                    }
                    if part.brief.trim().is_empty() {
                        return Err(format!("follow-up \"{title}\" needs a brief"));
                    }
                }
            }
            Self::Drop { reason } if reason.trim().is_empty() => {
                return Err("drop needs a reason".into());
            }
            Self::Drop { .. } => {}
        }
        Ok(())
    }
}
