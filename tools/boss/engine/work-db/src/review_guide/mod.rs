//! Review-guide persistence, source capture, and lifecycle operations.

pub(crate) mod review_guide_context;
pub(crate) mod review_guide_findings;
pub(crate) mod review_guide_jobs;
pub(crate) mod review_guide_lookup;
pub(crate) mod review_guide_recovery;
pub(crate) mod review_guide_rejected_replies;
pub(crate) mod review_guide_sources;
pub(crate) mod review_guide_submission;
pub(crate) mod review_guide_when_ready;

pub use review_guide_jobs::guide_updates::chain_has_active_writer;
pub use review_guide_jobs::{
    GuideRunner, PrReviewGuideAttempt, PrReviewGuideSummary, PrReviewGuideVersion, PrTerminalDisposition,
    PublishReviewGuideOutcome, RetryReviewGuideOutcome, ReviewGuideReenqueueReport, to_wire_review_guide_summary,
};
pub use review_guide_lookup::{ReviewGuideLookupError, ReviewGuideSnapshot};
pub use review_guide_recovery::OrphanedGuideSubmission;
pub use review_guide_sources::{
    PrReviewGuideSourceCapture, PrSourceCapturePersistOutcome, PrSourceCaptureTrigger, set_before_packet_read_hook,
};
