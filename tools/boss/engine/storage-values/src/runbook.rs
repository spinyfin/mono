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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct RunbookStepState {
    pub step_id: String,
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
    /// Work is still running; this is evidence, not a failed check.
    InProgress,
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
