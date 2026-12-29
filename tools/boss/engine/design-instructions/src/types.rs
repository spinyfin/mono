use serde::{Deserialize, Serialize};

/// Identifies one instruction, never a mutable description as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstructionRef {
    DesignComment {
        comment_id: String,
    },
    /// A PR conversation comment (issue comment API), excluding inline reviews.
    #[serde(rename = "pull_request_comment")]
    PullRequestConversationComment {
        repository: String,
        pr_number: u64,
        comment_id: u64,
    },
    QuestionAnswer {
        question_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer_id: Option<String>,
    },
    WorkItemInstruction {
        work_item_id: String,
        instruction_id: String,
    },
}

/// Engine evidence, not a field accepted in a frontend request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstructionAuthor {
    RegisteredApp {
        peer_pid: i32,
    },
    Agent,
    Bot,
    #[default]
    Unverifiable,
}

impl InstructionAuthor {
    /// Unknown terminals, absent credentials, and app descendants do not
    /// establish that the user wrote the text. Known agents take priority.
    pub fn from_local_peer(peer_pid: Option<i32>, verified_app_pid: Option<i32>, is_agent: bool) -> Self {
        if is_agent {
            Self::Agent
        } else if let Some(pid) = peer_pid.filter(|pid| *pid > 0 && Some(*pid) == verified_app_pid) {
            Self::RegisteredApp { peer_pid: pid }
        } else {
            Self::Unverifiable
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct InstructionSnapshot {
    pub reference: InstructionRef,
    /// Stable design work-item id, resolved by the engine at capture time.
    pub design_id: Option<String>,
    pub text: String,
    /// Question and available choices for an answer; empty for other sources.
    #[builder(default)]
    pub context: String,
    pub written_at: i64,
    pub author: InstructionAuthor,
    /// Transport or provider identity, independent of any display author.
    pub identity: Option<String>,
    /// Provider edit time, when supplied. Local status changes are not edits.
    pub source_version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstructionRefusal {
    Missing,
    NotWrittenByUser,
    AuthorNotVerifiable,
    AnotherDesign,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInstruction {
    pub snapshot: InstructionSnapshot,
    /// Monotonic observation: once an edit is observed it stays detectable.
    pub source_edited: bool,
}
