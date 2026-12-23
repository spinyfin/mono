//! Structured data model for pinned review-fix evidence.

/// Why pinned review-fix evidence could not be constructed at all and launch
/// composition fell back to existing revision prompt behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewFixFallbackReason {
    /// Execution is not a pre-merge review-finding revision.
    NotReviewFindingRevision,
    /// No pre-merge review verdict record was found for this revision.
    MissingReviewVerdict,
    /// The review verdict carried no reviewed commit SHA.
    MissingReviewedSha,
    /// No review findings could be extracted for this revision.
    MissingReviewFindings,
    /// Stored verdict JSON, SHA identity, or db state failed validation.
    UntrustedReviewEvidence,
}

impl ReviewFixFallbackReason {
    /// Stable reason code recorded in `TreatmentApplications`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotReviewFindingRevision => "not_review_finding_revision",
            Self::MissingReviewVerdict => "missing_review_verdict",
            Self::MissingReviewedSha => "missing_reviewed_sha",
            Self::MissingReviewFindings => "missing_review_findings",
            Self::UntrustedReviewEvidence => "untrusted_review_evidence",
        }
    }
}

impl std::fmt::Display for ReviewFixFallbackReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::error::Error for ReviewFixFallbackReason {}

/// Relationship between the reviewed commit SHA and the current PR / workspace head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadFreshness {
    /// Observed PR head matches `reviewed_sha` and no prior unpublished local
    /// commits were recovered into the working copy.
    Current,
    /// Observed PR head moved past (or diverged from) `reviewed_sha`.
    StaleMoved {
        current_head: String,
        recovered_local_work: bool,
    },
    /// PR head matches (or was unrecorded), and the engine recovered prior
    /// unpublished commits into this workspace above the baseline.
    RecoveredLocalWork { observed_head: Option<String> },
    /// Current PR head was unavailable or invalid at launch time.
    Unknown { reason: String },
}

impl HeadFreshness {
    /// True when the reviewed commit cannot be assumed to match the live head.
    pub fn is_stale_or_moved(&self) -> bool {
        matches!(self, Self::StaleMoved { .. } | Self::RecoveredLocalWork { .. })
    }
}

/// Compact 1-line finding reference without duplicating full finding prose.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct PinnedFindingRef {
    /// Stable finding id (e.g. `C1`) or ordinal label (`#1` for legacy findings).
    pub label: String,
    pub severity: String,
    pub category: String,
    pub file: String,
    pub location: Option<String>,
    pub title: String,
}

/// One numbered unified diff hunk pinned to the reviewed commit (or merge-base
/// for a deleted file).
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct AnchoredHunk {
    /// Human-readable line-range anchor, e.g. `reviewed commit L40-L52`.
    pub anchor_label: String,
    /// Unified `@@ ... @@` header plus line-numbered hunk body.
    pub numbered_diff: String,
}

/// Diff-hunk evidence status for one file cited by one or more findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileHunkState {
    /// Validated diff hunks pinned to `reviewed_sha`.
    Available {
        hunks: Vec<AnchoredHunk>,
        /// Explicit note when the shown hunks may not cover every finding: a
        /// cited location outside the changed hunks, or a finding with no anchor.
        outside_hunks_note: Option<String>,
    },
    /// Diff hunks were missing or omitted in stored artifacts.
    Unavailable { reason: String },
    /// Path or unified patch failed validation and was rejected as untrusted.
    Untrusted { reason: String },
}

/// Pinned diff evidence for one file across all findings referencing it.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct FileHunkEvidence {
    pub path: String,
    pub finding_labels: Vec<String>,
    pub state: FileHunkState,
}

/// Compact check status observed at `reviewed_sha`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct CheckOutcomeSummary {
    pub name: String,
    pub status: String,
}

/// Compact test/build target outcome recorded at `reviewed_sha`.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct TargetOutcomeSummary {
    pub label: String,
    pub status: String,
}

/// Recorded CI / test outcomes pinned to `reviewed_sha`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TestOutcomeEvidence {
    /// Stored CI / test evidence exists specifically for `reviewed_sha`.
    Recorded {
        overall_state: String,
        failing_checks: Vec<CheckOutcomeSummary>,
        pending_checks: Vec<CheckOutcomeSummary>,
        passed_check_count: usize,
        failing_targets: Vec<TargetOutcomeSummary>,
        untrusted_note: Option<String>,
    },
    /// No CI / test outcome is recorded for `reviewed_sha`.
    Unavailable { reason: String },
}

/// Complete pinned review-fix evidence packet ready for prompt rendering.
#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewFixEvidence {
    pub reviewed_sha: String,
    pub merge_base_sha: Option<String>,
    pub freshness: HeadFreshness,
    pub findings: Vec<PinnedFindingRef>,
    pub files: Vec<FileHunkEvidence>,
    pub test_outcomes: TestOutcomeEvidence,
}
