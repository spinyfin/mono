//! Additive releases keep epoch 1. Capabilities advertise optional affordances.

use crate::{Validate, ValidationError, v1};

pub const WIRE_EPOCH: u32 = 1;
pub const WIRE_EPOCH_METADATA: &str = "x-boss-wire-epoch";

/// Handshake capability for `BoardService.GetReviewGuide` /
/// `GetReviewGuideStream` and `WorkItem.review_guide`. Older engines omit it;
/// older clients ignore it.
pub const REVIEW_GUIDE_CAPABILITY: &str = "review-guide/1";
pub const CHAT_CLEAR_CAPABILITY: &str = "chat-clear/1";

/// Handshake capability for `BoardService.MergeWhenReady` and
/// `NavigatorCard.merge`. Older engines omit it; older clients ignore it.
pub const MERGE_WHEN_READY_CAPABILITY: &str = "merge-when-ready/1";

/// Handshake capability for `BoardService.ListWorkItemScreenshots` /
/// `GetWorkItemScreenshot` and `WorkItem.screenshots_available`. Older engines omit
/// it; older clients ignore it.
pub const WORK_ITEM_SCREENSHOTS_CAPABILITY: &str = "work-item-screenshots/1";

/// Handshake capability for `NAVIGATOR_SECTION_NEEDS_ATTENTION`,
/// `NavigatorCard.owner_questions`, and `WorkItem.owner_questions`. Older
/// engines reject the unknown section with `INVALID_ARGUMENT` and omit this
/// capability; older clients ignore it.
pub const OWNER_QUESTIONS_CAPABILITY: &str = "owner-questions/1";

/// Handshake capability for `BoardService.AnswerOwnerQuestion` and
/// `OwnerQuestion.answer_choices`. Older engines omit it; older clients
/// ignore it and keep showing questions as read-only.
pub const ANSWER_OWNER_QUESTIONS_CAPABILITY: &str = "answer-owner-questions/1";

/// `BoardService` work-item documents (`GetWorkItemDocumentStream`,
/// `WorkItem.document`, `WorkItem.review_guide_absence_reason`).
pub const WORK_ITEM_DOCUMENT_CAPABILITY: &str = "work-item-document/1";

/// Handshake capability for `RunbookService` and `RunbookSummary` on
/// `NavigatorCard` / `WorkItem`. Omitted when `RUNBOOK_SURFACE` is off.
pub const RUNBOOKS_CAPABILITY: &str = "runbooks/1";

/// Handshake capability for single-step declared action execution
/// (`StartStepAgent`, `ApproveStepAction`, `CancelStepAction`). Omitted until
/// a `StepActionExecutor` is configured and enabled (`RUNBOOK_STEP_AGENT`).
pub const RUNBOOK_STEP_AGENT_CAPABILITY: &str = "runbook-step-agent/1";

/// Negotiate this release's epoch. Capabilities come from the implemented server,
/// never from a static promise that every schema RPC is already implemented.
/// An incompatible peer gets a readable rejection before version-specific checks.
pub fn handshake(
    request: &v1::HandshakeRequest,
    engine_version: &str,
    server_capabilities: &[String],
) -> Result<v1::HandshakeResponse, ValidationError> {
    use v1::handshake_response::Outcome;
    validate_range(request)?;
    let outcome = if request.min_wire_epoch <= WIRE_EPOCH && request.max_wire_epoch >= WIRE_EPOCH {
        request.validate()?;
        Outcome::Accepted(v1::HandshakeAccepted {
            wire_epoch: WIRE_EPOCH,
            engine_version: engine_version.into(),
            server_capabilities: server_capabilities.to_vec(),
        })
    } else {
        Outcome::Rejected(v1::HandshakeReject {
            min_supported_epoch: WIRE_EPOCH,
            max_supported_epoch: WIRE_EPOCH,
            engine_version: engine_version.into(),
            upgrade_message: format!(
                "Client supports wire epochs {}..={}; engine supports {WIRE_EPOCH}. Update the client or engine to compatible versions.",
                request.min_wire_epoch, request.max_wire_epoch
            ),
        })
    };
    Ok(v1::HandshakeResponse { outcome: Some(outcome) })
}

pub(crate) fn validate_range(request: &v1::HandshakeRequest) -> Result<(), ValidationError> {
    if request.min_wire_epoch == 0 || request.min_wire_epoch > request.max_wire_epoch {
        return Err(ValidationError::Invalid("wire epoch range"));
    }
    Ok(())
}
