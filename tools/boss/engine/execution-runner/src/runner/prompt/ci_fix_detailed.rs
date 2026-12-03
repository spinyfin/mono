//! Treatment CI-fix brief: render the launch-time failure-detail JSON.

use crate::work::CiRemediation;

/// Markdown for the treated CI-fix brief, or `None` when the snapshot is
/// missing, malformed, or a recorded fallback — the caller then keeps today's
/// check list and log tail.
pub(super) fn try_render_detailed_failure(attempt: &CiRemediation) -> Option<String> {
    crate::ci_log_reader::format_detailed_brief(attempt.failure_detail.as_deref()?)
}
