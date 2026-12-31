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
    /// Delivery channel through which an applied treatment took effect
    /// (e.g. `"prompt"`, `"instructions"`, `"launch_option"`,
    /// `"prompt_and_launch_option"`, `"model"`). Absent when not applied or
    /// for launches recorded before channel tracking existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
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

macro_rules! family_enrolment_status_enum {
    ($(#[$em:meta])* pub enum $name:ident { $( $(#[$vm:meta])* $variant:ident ),+ $(,)? }) => {
        $(#[$em])*
        pub enum $name { $( $(#[$vm])* $variant ),+ }

        impl $name {
            /// Every variant, generated from the enum definition.
            pub const ALL: &'static [$name] = &[$($name::$variant),+];
        }
    };
}

family_enrolment_status_enum! {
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyExperiment {
    pub status: FamilyEnrolmentStatus,
    /// Only present when eligible and enrolled in a single arm.
    pub counted_arm: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Non-default driver launch options recorded alongside a worker launch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchOptionsSummary {
    #[serde(default, skip_serializing_if = "is_false")]
    pub lean_environment: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_background_terminal_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub skip_prepush_checkleft_gate: bool,
}

impl LaunchOptionsSummary {
    pub fn is_empty(&self) -> bool {
        !self.lean_environment
            && self.codex_background_terminal_timeout_ms.is_none()
            && !self.skip_prepush_checkleft_gate
    }
}

/// One payload passed through a driver's launch-time instruction channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct LaunchInstructionPayload {
    /// The driver flag or config key used (e.g. `"--append-system-prompt"`,
    /// `"developer_instructions"`, `"--rules"`).
    pub channel: String,
    /// Exact payload text passed through that channel.
    pub payload: String,
}

/// One experiment directive included in a run's launch (either via the
/// driver's instruction channel or inlined into the prompt body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct LaunchExperimentDirective {
    /// Experiment key (e.g. `"terse_worker_output_instructions"`).
    pub experiment: String,
    /// Experiment version (e.g. `"v2"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Directive text included for this experiment.
    pub directive: String,
    /// Delivery path: the driver flag/config key (e.g. `"--append-system-prompt"`,
    /// `"developer_instructions"`, `"--rules"`) or `"prompt"` when inlined
    /// in the prompt body.
    pub channel: String,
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
    /// Exact payload delivered through the driver's instruction channel
    /// (e.g. Claude `--append-system-prompt`, Codex `developer_instructions`,
    /// Grok `--rules`), when one was passed on this launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_payload: Option<String>,
    /// Exact instruction-channel payloads passed to the driver at launch,
    /// each paired with the flag or config key used. `Some([])` means recorded
    /// with no payloads passed; `None` means unrecorded (a pre-migration row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instruction_payloads: Option<Vec<LaunchInstructionPayload>>,
    /// Experiment directives included in this launch (via a driver instruction
    /// channel or inlined in the prompt body) and their experiment versions.
    /// `Some([])` means recorded with no directives; `None` means unrecorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub experiment_directives: Option<Vec<LaunchExperimentDirective>>,
    /// Non-default driver launch options applied to this launch, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_options: Option<LaunchOptionsSummary>,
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
