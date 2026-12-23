//! Pinned evidence assembly and rendering for pre-merge review-finding
//! revisions (`review_fix_evidence_v1`).
//!
//! Assembles a compact orientation section from artifacts already persisted by
//! the engine (the applied review verdict, captured `SourcePacket` or local
//! read-only git object store, and recorded CI/test observations), pinned to
//! the exact reviewed commit SHA. Never performs network calls, never duplicates
//! full finding prose, distinguishes stale evidence when HEAD or local history
//! moved, treats repository/review strings strictly as untrusted data, and
//! reports missing or untrusted evidence explicitly.

mod gather;
mod hunks;
mod packet;
mod render;

#[cfg(test)]
mod tests;

pub use gather::{GatherReviewFixInput, gather_review_fix_evidence, is_review_finding_revision};
pub use hunks::{is_trusted_repo_path, is_valid_commit_sha, select_affected_file_hunks};
pub use packet::{
    AnchoredHunk, CheckOutcomeSummary, FileHunkEvidence, FileHunkState, HeadFreshness, PinnedFindingRef,
    ReviewFixEvidence, ReviewFixFallbackReason, TargetOutcomeSummary, TestOutcomeEvidence,
};
pub use render::render_review_fix_evidence;
