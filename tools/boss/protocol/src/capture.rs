//! Worker-facing capture job types for `boss capture`.
//!
//! These are the engine's public request and reply shapes. They never carry
//! fleet host names, endpoints, certificates, or other credentials. Chunk
//! payloads are standard base64; decoded size is bounded by
//! [`MAX_CAPTURE_CHUNK_BYTES`].

use serde::{Deserialize, Serialize};

/// Maximum decoded size of one source-upload or result-download chunk.
/// Matches the portable capture client's transfer unit.
pub const MAX_CAPTURE_CHUNK_BYTES: usize = 256 * 1024;

/// Where the capture build source comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureSourceKind {
    /// Build the resolved remote commit. Local working-copy changes are not
    /// included.
    #[default]
    Remote,
    /// Apply a frozen workspace overlay on top of a fetchable base commit.
    Workspace,
}

/// Durable capture job state as reported to a worker. Host identity is omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureJobState {
    Accepted,
    Preparing,
    Building,
    Capturing,
    Cleaning,
    Succeeded,
    Failed,
    Cancelled,
    Recovering,
    Quarantined,
    /// No eligible host before the queue deadline, or the service is otherwise
    /// unreachable. Explicit local fallback may be eligible.
    RemoteUnavailable,
    /// The `remote_screenshot_capture` kill switch refused a new admission.
    Disabled,
    /// Endpoint manifest or trust bundle is not installed.
    NotConfigured,
    /// Acceptance on the journaled host could not be confirmed.
    OutcomeUnknown,
}

/// One verified (or incomplete) capture artifact listed on a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CaptureArtifact {
    pub complete: bool,
    pub name: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
}

/// Sanitized job view returned to workers. No host name, endpoint, or
/// credential fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CaptureJobView {
    pub cleanup_verified: bool,
    pub cursor: u64,
    pub fallback_eligible: bool,
    pub request_id: String,
    pub state: CaptureJobState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[builder(default)]
    pub artifacts: Vec<CaptureArtifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_failure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
}

/// Why a capture request was refused. Fleet secrets are never included.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureRefusalCode {
    Busy,
    Confinement,
    Disabled,
    Incompatible,
    Invalid,
    NotConfigured,
    NotEligible,
    OutcomeUnknown,
    RemoteUnavailable,
    Unauthorized,
}

/// Typed refusal for a capture request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CaptureRefusal {
    pub code: CaptureRefusalCode,
    pub fallback_eligible: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
}

/// Authorization to run a version-pinned local capture runner. Never includes
/// fleet credentials or host identity. The engine does not launch the runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CaptureLocalFallbackAuthorization {
    pub after_unavailable: String,
    pub request_id: String,
    pub runner_requirement: String,
    pub warning: String,
}

/// Acknowledgement of one accepted source-upload chunk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CaptureSourceChunkAck {
    pub eof: bool,
    pub offset: u64,
    pub request_id: String,
    pub upload_id: String,
}

/// One bounded result-download chunk. `data_base64` is standard base64 of at
/// most [`MAX_CAPTURE_CHUNK_BYTES`] decoded bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct CaptureResultChunk {
    pub data_base64: String,
    pub eof: bool,
    pub offset: u64,
    pub sha256: String,
    pub size: u64,
    pub artifact: String,
    pub request_id: String,
}

/// Warning printed when local fallback is authorized. Local windows and
/// verification dialogs may appear.
pub const CAPTURE_LOCAL_FALLBACK_WARNING: &str = "Local capture is authorized. Local app windows and verification dialogs may appear. \
     No fleet secrets were returned.";

/// What the CLI must install before a local run. The engine never builds a
/// substitute runner.
pub const CAPTURE_LOCAL_RUNNER_REQUIREMENT: &str = "Install the version-pinned capture runner from the Boss release. \
     The engine will not build or launch an untracked substitute.";
