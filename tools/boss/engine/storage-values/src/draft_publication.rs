//! Audit property and basis constants for draft PR lifecycle events.
//!
//! Shared between the work database (writer), the draft publisher (caller),
//! and work-item history (reader) so names and wording cannot drift.

/// Audit property recorded once when the engine takes ownership of a draft.
pub const DRAFT_CREATED_PROPERTY: &str = "pr_draft_created";
/// Audit property recorded when an owned draft is first seen published, and
/// again each time a PR returned to draft is published.
pub const DRAFT_PUBLISHED_PROPERTY: &str = "pr_draft_published";
/// Audit property recorded when a ready PR is seen as a draft again.
pub const DRAFT_RETURNED_PROPERTY: &str = "pr_draft_returned";
/// Audit basis of a publication the engine asked GitHub for.
pub const MARKED_READY_BASIS: &str = "draft_publication_marked_ready";
/// Audit basis of a change first seen on GitHub, made by someone else.
pub const OBSERVED_BASIS: &str = "draft_publication_observed";
