/// Historical key of the review-guide experiment. Adopted on 2026-12-03 as the
/// unconditional default (one guide when the PR is ready or opened, at `small`
/// effort). The key is never reused; launch records still carry it for
/// historical reads.
pub const REVIEW_GUIDE_WHEN_READY_EXPERIMENT: &str = "review_guide_when_ready";
