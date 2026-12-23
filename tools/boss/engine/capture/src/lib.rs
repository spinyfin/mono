//! Authenticated capture admission, durable ownership and bounded transfers.
//! The application supplies caller attribution; this crate owns capture policy.
mod download;
mod ownership;
mod runtime;
mod service;
mod source;
mod validation;

#[cfg(test)]
mod adapter_tests;
#[cfg(any(test, feature = "test-support"))]
pub mod fake;
#[cfg(test)]
mod tests;

pub use runtime::{CaptureRuntime, CaptureSubmitSpec, CaptureTransportError, RouterRuntime};
pub use service::CaptureService;
pub use validation::canonical_slug;

use boss_protocol::{CaptureJobState, CaptureJobView, CaptureRefusal, CaptureRefusalCode, FrontendEvent};
use std::path::PathBuf;

/// A worker-facing capture reply plus whether a submit replayed an existing
/// request id. Replay accounting must not depend on parsing the event.
#[derive(Debug)]
pub struct CaptureReply {
    pub event: FrontendEvent,
    pub replayed: bool,
}

/// Derived by the engine from the authenticated connection, never worker input.
#[derive(Clone, Debug)]
pub struct CaptureCaller {
    pub execution_id: String,
    pub work_item_id: String,
    pub workspace: PathBuf,
    pub product_slug: String,
}

fn refusal(code: CaptureRefusalCode, message: impl Into<String>) -> CaptureRefusal {
    CaptureRefusal::builder()
        .code(code)
        .fallback_eligible(false)
        .message(message)
        .build()
}

fn invalid(message: impl Into<String>) -> CaptureRefusal {
    refusal(CaptureRefusalCode::Invalid, message)
}

fn internal(error: impl std::fmt::Display) -> CaptureRefusal {
    tracing::warn!(error = %error, "capture storage operation failed");
    invalid("capture storage is unavailable")
}

fn view_for(request_id: &str, state: CaptureJobState, fallback_eligible: bool) -> CaptureJobView {
    CaptureJobView::builder()
        .cleanup_verified(false)
        .cursor(0)
        .fallback_eligible(fallback_eligible)
        .request_id(request_id)
        .state(state)
        .build()
}

fn transport_refusal(error: CaptureTransportError, request_id: &str) -> CaptureRefusal {
    use CaptureTransportError as E;
    let (code, eligible, message) = match error {
        E::Busy => (CaptureRefusalCode::Busy, false, "no capture host is free"),
        E::Disabled => (CaptureRefusalCode::Disabled, false, "remote capture is disabled"),
        E::Incompatible => (
            CaptureRefusalCode::Incompatible,
            false,
            "capture fleet is incompatible with this request",
        ),
        E::Invalid(_) => (
            CaptureRefusalCode::Invalid,
            false,
            "capture request could not be completed",
        ),
        E::NotSubmitted => (
            CaptureRefusalCode::Invalid,
            false,
            "capture request could not be completed",
        ),
        E::NotConfigured => (
            CaptureRefusalCode::NotConfigured,
            false,
            "capture endpoint manifest or trust bundle is not installed",
        ),
        E::OutcomeUnknown { .. } => (
            CaptureRefusalCode::OutcomeUnknown,
            false,
            "capture acceptance could not be confirmed; query this request before retrying",
        ),
        E::RemoteUnavailable => (
            CaptureRefusalCode::RemoteUnavailable,
            true,
            "capture hosts are unavailable",
        ),
        E::Unauthorized => (
            CaptureRefusalCode::Unauthorized,
            false,
            "capture request is not authorized",
        ),
        E::Unavailable => (
            CaptureRefusalCode::RemoteUnavailable,
            false,
            "capture hosts are unavailable",
        ),
    };
    CaptureRefusal::builder()
        .code(code)
        .fallback_eligible(eligible)
        .message(message)
        .request_id(request_id)
        .build()
}

fn job_event(job: CaptureJobView) -> FrontendEvent {
    FrontendEvent::CaptureJob { job }
}
