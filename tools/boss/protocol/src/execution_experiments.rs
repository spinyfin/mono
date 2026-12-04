//! Recorded run arms and the separate PR-family cost-report attribution.
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What the engine recorded about the token experiments one execution drew.
///
/// Everything here is read from rows written at launch; nothing is drawn from
/// or re-evaluated against current feature flags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionExperiments {
    /// `None` arms means missing or unreadable; an empty map means recorded
    /// with no experiments.
    pub arms: Option<BTreeMap<String, String>>,
    /// Whether each drawn treatment reached the latest launch. `None` when no
    /// launch evidence was recorded (a launch that predates it, or one that
    /// never got far enough to record).
    #[serde(default)]
    pub launch: Option<ExperimentLaunch>,
    pub family: Option<ExperimentFamily>,
}

/// Application outcomes recorded with the most recent launch of an execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentLaunch {
    pub launch_id: i64,
    /// One entry per experiment key recorded for the launch.
    pub applications: BTreeMap<String, ExperimentApplication>,
}

/// Whether one experiment's treatment was applied to a launch, decided at the
/// launch site and recorded then.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExperimentApplication {
    pub applied: bool,
    /// Why the treatment was not applied; absent when it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ExperimentFamily {
    pub root_id: String,
    /// Whether the family has an outcome ledger row and a non-deleted PR root.
    pub report_eligible: bool,
    pub first_execution_id: Option<String>,
    pub first_launch_arms: Option<BTreeMap<String, String>>,
    /// Union of keys recorded by the family and the requested executions.
    /// An absent key is not enrolled when all launch sets were recorded.
    pub experiments: BTreeMap<String, FamilyExperiment>,
    pub unlisted_status: FamilyEnrolmentStatus,
}

/// How a PR family is classified for one experiment in the cost report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FamilyEnrolmentStatus {
    Enrolled,
    Mixed,
    Stopped,
    NotEnrolled,
    NotApplicable,
    NotRecorded,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyExperiment {
    pub status: FamilyEnrolmentStatus,
    /// Only present when eligible and enrolled in a single arm.
    pub counted_arm: Option<String>,
}

/// One recorded worker launch, without its prompt body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct LaunchPromptSummary {
    pub launch_id: i64,
    pub driver: String,
    pub model: String,
    pub transport: String,
    pub created_at: String,
    pub prompt_bytes: u64,
    pub arms: Option<BTreeMap<String, String>>,
    pub applications: BTreeMap<String, ExperimentApplication>,
}

/// Why a launch prompt body is not in a [`FrontendEvent::ExecutionLaunchPrompt`](crate::FrontendEvent).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaunchPromptState {
    /// The prompt body is in the response.
    Recorded,
    /// The launch is recorded but its prompt body was removed by retention.
    Pruned,
    /// The execution has no recorded launch (or not the requested one).
    NotRecorded,
}
