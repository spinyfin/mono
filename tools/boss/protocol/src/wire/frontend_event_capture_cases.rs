//! Capture event cases for [`super::frontend_event_wire_tests`].

use super::super::*;
use super::TagCase;

pub(super) fn tag_cases() -> Vec<TagCase> {
    vec![
        TagCase {
            label: "CaptureJob",
            event: FrontendEvent::CaptureJob {
                job: crate::CaptureJobView::builder()
                    .cleanup_verified(true)
                    .cursor(1)
                    .fallback_eligible(false)
                    .request_id("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                    .state(crate::CaptureJobState::Succeeded)
                    .build(),
            },
            expected_tag: "capture_job",
        },
        TagCase {
            label: "CaptureLocalFallbackAuthorized",
            event: FrontendEvent::CaptureLocalFallbackAuthorized {
                authorization: crate::CaptureLocalFallbackAuthorization::builder()
                    .after_unavailable("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                    .request_id("bbbbbbbb-cccc-4ddd-8eee-ffffffffffff")
                    .runner_requirement(crate::CAPTURE_LOCAL_RUNNER_REQUIREMENT)
                    .warning(crate::CAPTURE_LOCAL_FALLBACK_WARNING)
                    .build(),
            },
            expected_tag: "capture_local_fallback_authorized",
        },
        TagCase {
            label: "CaptureRefused",
            event: FrontendEvent::CaptureRefused {
                refusal: crate::CaptureRefusal::builder()
                    .code(crate::CaptureRefusalCode::NotConfigured)
                    .fallback_eligible(false)
                    .message("capture is not configured")
                    .build(),
            },
            expected_tag: "capture_refused",
        },
        TagCase {
            label: "CaptureResultChunk",
            event: FrontendEvent::CaptureResultChunk {
                chunk: crate::CaptureResultChunk::builder()
                    .data_base64(String::new())
                    .eof(true)
                    .offset(0)
                    .sha256("a".repeat(64))
                    .size(0)
                    .artifact("board.png")
                    .request_id("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                    .build(),
            },
            expected_tag: "capture_result_chunk",
        },
        TagCase {
            label: "CaptureSourceChunkAccepted",
            event: FrontendEvent::CaptureSourceChunkAccepted {
                ack: crate::CaptureSourceChunkAck::builder()
                    .eof(true)
                    .offset(0)
                    .request_id("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee")
                    .upload_id("up_1")
                    .build(),
            },
            expected_tag: "capture_source_chunk_accepted",
        },
    ]
}
