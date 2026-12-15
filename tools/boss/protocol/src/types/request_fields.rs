//! The structured content beside an owner question. Legacy wording stays intact.

use serde::{Deserialize, Serialize};

use super::{OperatorAnswer, OperatorAnswerType, OperatorChoiceOption, OwnerAction};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestChoice {
    pub actions: Vec<OwnerAction>,
    pub consequence: String,
    pub label: String,
    /// Per-item cards bind this label to the selected item in `answer_type`;
    /// they do not carry a single answer applying the option to every item.
    pub answer: Option<OperatorAnswer>,
    pub option: Option<OperatorChoiceOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RequestFields {
    pub answer_type: OperatorAnswerType,
    pub choices: Vec<RequestChoice>,
    pub complete_item_on_yes: bool,
    pub details: String,
    pub premises: Vec<RequestPremise>,
    pub producer: RequestProducer,
    pub reason: RequestReason,
    pub verdict: RequestShadowVerdict,
    pub look_at: Option<RequestLookAt>,
    pub recommendation: Option<RequestRecommendation>,
    pub subject: Option<RequestSubject>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestFinding {
    pub field: String,
    pub message: String,
    pub rule: RequestRule,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestLookAt {
    Pointers { pointers: Vec<RequestPointer> },
    NothingToInspect { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestPointer {
    PrFile {
        pr_url: String,
        path: String,
        start_line: u32,
        end_line: u32,
    },
    CiJob {
        url: String,
    },
    ReviewFinding {
        finding_id: String,
    },
    DocumentAnchor {
        path: String,
        anchor: String,
    },
    WorkItem {
        work_item_id: String,
    },
    StagedBatch {
        planner_run_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestPremise {
    WorkItemOpen {
        work_item_id: String,
    },
    PrOpen {
        pr_url: String,
    },
    AskingRunWaiting {
        execution_id: String,
    },
    CheckFailing {
        pr_url: String,
        check: String,
    },
    DependencyUnmet {
        prerequisite_id: String,
    },
    FindingOpen {
        finding_id: String,
    },
    ManifestEntryPresent {
        pr_url: String,
        path: String,
        anchor: String,
    },
    StagedBatchUnreleased {
        planner_run_id: String,
    },
    PlannerRunLatest {
        project_id: String,
        planner_run_id: String,
    },
    ProducerReconciles {
        producer: String,
        key: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestProducer {
    Worker,
    Reviewer,
    Engine,
    BgForwardedVerbatim,
    BgRewritten,
    BgRaised,
    FailOpenPassthrough,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestReason {
    pub explanation: String,
    /// Older producers do not supply a class. Admission records that gap.
    pub class: Option<RequestReasonClass>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestReasonClass {
    OwnerOnlyAction,
    ProductChoice,
    AutomaticRemediesExhausted,
    ConflictingInstructions,
    ReleaseConfirmation,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestRecommendation {
    Choice { label: String, reason: String },
    NoRecommendation { reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestRule {
    ExplanationSections,
    Subject,
    Reason,
    LookAt,
    Choices,
    Recommendation,
    Premises,
    InternalId,
    OwnerVoicedLabel,
    CliInstructions,
    MissingContentReference,
    ProcessVocabulary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestShadowVerdict {
    pub findings: Vec<RequestFinding>,
}

impl RequestShadowVerdict {
    pub fn would_refuse(&self) -> bool {
        !self.findings.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RequestSubject {
    WorkItem {
        work_item_id: String,
        pr_url: Option<String>,
    },
    Project {
        project_id: String,
    },
    Document {
        path: String,
        anchor: String,
        pr_url: String,
    },
}

impl RequestSubject {
    /// Stable indexed identity; document anchors remain in the JSON value.
    pub fn kind_and_key(&self) -> (&'static str, &str) {
        match self {
            Self::WorkItem { work_item_id, .. } => ("work_item", work_item_id),
            Self::Project { project_id } => ("project", project_id),
            Self::Document { path, .. } => ("document", path),
        }
    }

    pub fn default_premises(&self) -> Vec<RequestPremise> {
        match self {
            Self::WorkItem { work_item_id, pr_url } => {
                let mut premises = vec![RequestPremise::WorkItemOpen {
                    work_item_id: work_item_id.clone(),
                }];
                if let Some(pr_url) = pr_url {
                    premises.push(RequestPremise::PrOpen { pr_url: pr_url.clone() });
                }
                premises
            }
            Self::Project { project_id } => vec![RequestPremise::WorkItemOpen {
                work_item_id: project_id.clone(),
            }],
            Self::Document { path, anchor, pr_url } => vec![
                RequestPremise::PrOpen { pr_url: pr_url.clone() },
                RequestPremise::ManifestEntryPresent {
                    pr_url: pr_url.clone(),
                    path: path.clone(),
                    anchor: anchor.clone(),
                },
            ],
        }
    }
}
