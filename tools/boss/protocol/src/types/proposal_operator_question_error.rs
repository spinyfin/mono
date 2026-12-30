use serde::{Deserialize, Serialize};

use super::OperatorAnswer;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OpenOperatorQuestionSummary {
    pub id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub execution_id: String,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum OperatorQuestionError {
    NotFound,
    Ambiguous {
        work_item_id: String,
        questions: Vec<OpenOperatorQuestionSummary>,
    },
    Conflict {
        state: String,
        answer: Option<OperatorAnswer>,
    },
    LiveExecution {
        execution_id: String,
        status: String,
    },
    ValidationFailed {
        message: String,
    },
}

impl std::fmt::Display for OperatorQuestionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no operator question found for that id"),
            Self::Ambiguous {
                work_item_id,
                questions,
            } => {
                write!(
                    f,
                    "work item {work_item_id} has {} open operator questions; pass a specific question id: ",
                    questions.len()
                )?;
                let listed = questions
                    .iter()
                    .map(|q| {
                        if q.execution_id.is_empty() {
                            format!("{} ({:?})", q.id, q.text)
                        } else {
                            format!("{} [{}] ({:?})", q.id, q.execution_id, q.text)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{listed}")
            }
            Self::Conflict { state, answer } => {
                write!(f, "the question can no longer be answered (state: {state}")?;
                match answer {
                    Some(OperatorAnswer::YesNo { value }) => {
                        write!(f, ", recorded answer: {}", if *value { "yes" } else { "no" })?;
                    }
                    Some(OperatorAnswer::MultipleChoice { value }) => {
                        write!(f, ", recorded answer: {value}")?;
                    }
                    Some(OperatorAnswer::PerItemChoice { choices }) => {
                        let summary = choices
                            .iter()
                            .map(|(id, value)| format!("{id}={value}"))
                            .collect::<Vec<_>>()
                            .join("; ");
                        write!(f, ", recorded answer: {summary}")?;
                    }
                    None => {}
                }
                write!(f, ")")
            }
            Self::LiveExecution { execution_id, status } => write!(
                f,
                "a live run ({execution_id}, state: {status}) owns this work item; wait for it to finish, stop it, or dismiss the card before choosing an item-changing option"
            ),
            Self::ValidationFailed { message } => write!(f, "invalid answer: {message}"),
        }
    }
}
impl std::error::Error for OperatorQuestionError {}
