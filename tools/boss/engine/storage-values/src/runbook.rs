//! Runbook truth and claims are deliberately different types and write paths.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StepState {
    Blocked,
    Ready,
    AwaitingApproval,
    AgentRunning,
    Checking,
    Checked,
    Failed,
    Regressed,
    UnverifiableDone,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepClaim {
    pub actor: String,
    pub at: String,
    pub note: String,
}

/// Public certificate/profile metadata only; never file bytes, paths or passwords.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct LocalSigningFacts {
    pub cert_subject_cn: String,
    pub cert_team_id: String,
    pub cert_sha1_hex: String,
    pub cert_not_after_ms: i64,
    pub profile_name: String,
    pub profile_uuid: String,
    pub profile_team_id: String,
    pub profile_app_id: String,
    pub profile_get_task_allow: bool,
    pub profile_device_count: u32,
    pub profile_cert_sha1s: Vec<String>,
    pub profile_expires_at_ms: i64,
}

/// Pins the passing release rather than following the newest hourly build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedBuild {
    pub marketing_version: String,
    pub buildkite_build_number: u64,
    pub testflight_build_numbers: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepEvidenceDetail {
    pub signing: Option<LocalSigningFacts>,
    pub verified_build: Option<VerifiedBuild>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepActorKind {
    #[default]
    Unspecified,
    Person,
    Agent,
    Either,
}

impl StepActorKind {
    pub fn from_persisted(value: &str) -> Self {
        match value {
            "person" => Self::Person,
            "agent" => Self::Agent,
            "either" => Self::Either,
            _ => Self::Unspecified,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Agent => "agent",
            Self::Either => "either",
            Self::Unspecified => "",
        }
    }
}

/// Pure input row for [`summarize_runbook_steps`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunbookStepSummaryInput<'a> {
    pub step_id: &'a str,
    pub title: &'a str,
    pub state: StepState,
    pub check_stale: bool,
    pub actor: StepActorKind,
}

/// Shared summary counts and next-step label used by both the WorkDb card
/// projection and the `RunbookService` stream summary.
#[derive(Debug, Clone, Default, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct RunbookSummaryCounts {
    pub applicable_total: u32,
    pub checked: u32,
    pub unverifiable_done: u32,
    pub owner_actionable_steps: u32,
    pub active_actions: u32,
    pub awaiting_approval: u32,
    pub regressed: u32,
    pub next_step_label: String,
}

/// Compute summary counts and the next-step label from ordered active steps.
pub fn summarize_runbook_steps<'a>(
    steps: impl IntoIterator<Item = RunbookStepSummaryInput<'a>>,
) -> RunbookSummaryCounts {
    let steps: Vec<RunbookStepSummaryInput<'a>> = steps.into_iter().collect();
    let mut counts = RunbookSummaryCounts::default();
    for step in &steps {
        counts.applicable_total += 1;
        match step.state {
            StepState::Checked if !step.check_stale => counts.checked += 1,
            StepState::UnverifiableDone if !step.check_stale => counts.unverifiable_done += 1,
            StepState::Regressed => {
                counts.regressed += 1;
                counts.owner_actionable_steps += 1;
            }
            StepState::AwaitingApproval => {
                counts.awaiting_approval += 1;
                counts.owner_actionable_steps += 1;
            }
            StepState::Failed => counts.owner_actionable_steps += 1,
            StepState::Ready if matches!(step.actor, StepActorKind::Person | StepActorKind::Either) => {
                counts.owner_actionable_steps += 1;
            }
            StepState::AgentRunning => counts.active_actions += 1,
            _ => {}
        }
    }
    let pick = |predicate: &dyn Fn(&RunbookStepSummaryInput<'a>) -> bool| steps.iter().find(|step| predicate(step));
    let next = pick(&|s| s.state == StepState::AwaitingApproval)
        .or_else(|| pick(&|s| s.state == StepState::Regressed))
        .or_else(|| pick(&|s| s.state == StepState::Failed))
        .or_else(|| pick(&|s| s.state == StepState::Ready && s.actor != StepActorKind::Agent))
        .or_else(|| pick(&|s| s.state == StepState::Ready && s.actor == StepActorKind::Agent))
        .or_else(|| pick(&|s| s.state == StepState::AgentRunning))
        .or_else(|| pick(&|s| s.state == StepState::Checking))
        .or_else(|| pick(&|s| s.state == StepState::Blocked));
    counts.next_step_label = next
        .map(|step| format!("{}: {}", step.step_id, step.title))
        .unwrap_or_default();
    counts
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RunbookStepState {
    pub step_id: String,
    #[builder(default)]
    pub title: String,
    #[builder(default)]
    pub actor: String,
    pub state: StepState,
    pub check_kind: String,
    pub check_fingerprint_sha256: String,
    pub check_stale: bool,
    pub active: bool,
    pub last_checked_at: Option<String>,
    pub satisfied_at: Option<String>,
    pub regressed_at: Option<String>,
    pub evidence_summary: Option<String>,
    pub evidence_detail: Option<StepEvidenceDetail>,
    pub failure_reason: Option<String>,
    pub claim: Option<StepClaim>,
    pub handback_json: Option<String>,
    pub pending_proposal_json: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RunbookRun {
    pub id: String,
    pub work_item_id: String,
    pub source_kind: String,
    pub source_path: Option<String>,
    pub definition_sha256: String,
    pub created_at: String,
    pub updated_at: String,
    pub steps: Vec<RunbookStepState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RunbookStepEvent {
    pub id: String,
    pub step_id: String,
    pub event_kind: String,
    pub actor: String,
    pub summary: String,
    pub detail_json: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckOutcome {
    Pass,
    NotYetPresent,
    FailMalformed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckReason {
    Passive,
    Explicit,
    PostAction,
}

/// Supplied only by check evaluators. Claims have no route to this structure.
#[derive(Debug, Clone, bon::Builder)]
#[builder(on(String, into))]
pub struct RunbookCheckResult {
    pub check_fingerprint_sha256: String,
    pub outcome: CheckOutcome,
    pub reason: CheckReason,
    pub summary: String,
    pub detail: Option<StepEvidenceDetail>,
}
