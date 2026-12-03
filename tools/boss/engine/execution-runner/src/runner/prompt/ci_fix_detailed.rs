//! Treatment CI-fix brief: render the mint-time failure-detail JSON.

use crate::work::CiRemediation;

/// Markdown for the treated CI-fix brief, or `None` when the snapshot is
/// missing, malformed, or a recorded fallback — the caller then keeps today's
/// check list and log tail.
pub(super) fn try_render_detailed_failure(attempt: &CiRemediation) -> Option<String> {
    crate::ci_log_reader::format_detailed_brief(attempt.failure_detail.as_deref()?)
}

/// Step 2 evidence: point at the detailed failure when it was rendered,
/// otherwise embed the engine-collected log tail (or say none was produced).
pub(super) fn push_failure_evidence(out: &mut String, attempt: &CiRemediation, detailed: bool) {
    if detailed {
        out.push_str(
            "The gathered failure detail is in **Detailed failure** above. Classify from that \
             evidence; fetch a fuller log only if the excerpt is not decisive.\n\n",
        );
        return;
    }
    out.push_str("Engine-collected log excerpt (failing job tail):\n\n");
    match attempt.log_excerpt.as_deref().map(str::trim) {
        Some(tail) if !tail.is_empty() => {
            out.push_str("```\n");
            out.push_str(tail);
            out.push_str("\n```\n\n");
        }
        _ => {
            out.push_str(
                "_The engine's pre-spawn log fetch did not produce an excerpt for this attempt. \
                 Use the ready-to-run commands above (`bk job log --pipeline …`) or \
                 `gh run view --log-failed --job <job-id>` (job id from the failing check URL)._\n\n",
            );
        }
    }
}
