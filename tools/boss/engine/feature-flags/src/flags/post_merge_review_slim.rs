/// Historical key of the slim post-merge review experiment. Adopted on
/// 2026-12-03 as the unconditional default (medium effort, embedded diff without
/// lockfiles, and no recursive post-merge review of review-minted follow-ups).
/// The key is never reused; launch records still carry it for historical reads.
pub const POST_MERGE_REVIEW_SLIM_EXPERIMENT: &str = "post_merge_review_slim";
