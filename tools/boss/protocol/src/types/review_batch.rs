//! Durable review-batch contract shared by classification, scheduling, and
//! persistence.
//!
//! A batch freezes the immutable PR target and its metadata-derived review
//! profile before any reviewer is scheduled. Member rows then record one
//! role-specific attempt, including the resolved provider model and effort.

use serde::{Deserialize, Serialize};

/// The review profile selected from immutable PR metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewProfile {
    Light,
    Standard,
    Deep,
}

impl ReviewProfile {
    /// The model capability tier selected for this profile.
    pub const fn model_tier(self) -> ReviewModelTier {
        match self {
            Self::Light => ReviewModelTier::Fast,
            Self::Standard => ReviewModelTier::Balanced,
            Self::Deep => ReviewModelTier::Strong,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Standard => "standard",
            Self::Deep => "deep",
        }
    }
}

impl std::fmt::Display for ReviewProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewProfile {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "light" => Ok(Self::Light),
            "standard" => Ok(Self::Standard),
            "deep" => Ok(Self::Deep),
            _ => Err(format!("unknown review profile: {value}")),
        }
    }
}

/// A driver's model-selection capability tier for review work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewModelTier {
    Fast,
    Balanced,
    Strong,
}

/// Lexical complexity signals derived from changed paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewComplexityFlag {
    DatabaseSchemaMigration,
    AuthPermissionsSandbox,
    SchedulerConcurrencyLifecycle,
    BuildReleaseDependency,
}

/// Production-language buckets counted by the profile classifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewLanguageBucket {
    Rust,
    Swift,
    Starlark,
    Shell,
    Web,
    Other,
}

/// Required GitHub metadata unavailable while a profile was classified.
///
/// Missing metadata conservatively selects [`ReviewProfile::Standard`], but
/// remains visible in the persisted snapshot rather than being treated as a
/// small change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewMetadataField {
    Additions,
    Deletions,
    ChangedFiles,
}

/// Complete immutable input and result of PR review classification.
///
/// `changed_files` preserves the raw GitHub paths. The remaining collections
/// are normalized, deterministic derivations used for audit and policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewClassification {
    pub changed_files: Vec<String>,
    pub complexity_flags: Vec<ReviewComplexityFlag>,
    pub has_production_code: bool,
    pub metadata_missing: Vec<ReviewMetadataField>,
    pub production_languages: Vec<ReviewLanguageBucket>,
    pub profile: ReviewProfile,
    pub subsystem_buckets: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub additions: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletions: Option<i64>,
}

/// Whether a batch targets an open PR head or a landed merge commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewBatchPhase {
    PreMerge,
    PostMerge,
}

impl ReviewBatchPhase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::PreMerge => "pre_merge",
            Self::PostMerge => "post_merge",
        }
    }
}

impl std::fmt::Display for ReviewBatchPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewBatchPhase {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pre_merge" => Ok(Self::PreMerge),
            "post_merge" => Ok(Self::PostMerge),
            _ => Err(format!("unknown review batch phase: {value}")),
        }
    }
}

/// Lifecycle state of a review batch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewBatchStatus {
    Collecting,
    Supervising,
    Applying,
    Completed,
    Failed,
}

impl ReviewBatchStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Collecting => "collecting",
            Self::Supervising => "supervising",
            Self::Applying => "applying",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for ReviewBatchStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewBatchStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "collecting" => Ok(Self::Collecting),
            "supervising" => Ok(Self::Supervising),
            "applying" => Ok(Self::Applying),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            _ => Err(format!("unknown review batch status: {value}")),
        }
    }
}

/// Fixed role of an independently persisted review member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewBatchMemberRole {
    AgyReviewer,
    ClaudeReviewer,
    CodexReviewer,
    GrokReviewer,
    Supervisor,
    PostMergeReviewer,
}

impl ReviewBatchMemberRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgyReviewer => "agy_reviewer",
            Self::ClaudeReviewer => "claude_reviewer",
            Self::CodexReviewer => "codex_reviewer",
            Self::GrokReviewer => "grok_reviewer",
            Self::Supervisor => "supervisor",
            Self::PostMergeReviewer => "post_merge_reviewer",
        }
    }

    /// Driver slug this leaf role reviews as, or `None` for supervisor and
    /// post-merge members (those are not configured through the reviewer pair).
    pub const fn leaf_driver_slug(self) -> Option<&'static str> {
        match self {
            Self::AgyReviewer => Some("agy"),
            Self::ClaudeReviewer => Some("claude"),
            Self::CodexReviewer => Some("codex"),
            Self::GrokReviewer => Some("grok"),
            Self::Supervisor | Self::PostMergeReviewer => None,
        }
    }

    /// Inverse of [`Self::leaf_driver_slug`] for a leaf reviewer slug.
    pub fn from_leaf_driver_slug(slug: &str) -> Option<Self> {
        match slug {
            "agy" => Some(Self::AgyReviewer),
            "claude" => Some(Self::ClaudeReviewer),
            "codex" => Some(Self::CodexReviewer),
            "grok" => Some(Self::GrokReviewer),
            _ => None,
        }
    }
}

impl std::fmt::Display for ReviewBatchMemberRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewBatchMemberRole {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "agy_reviewer" => Ok(Self::AgyReviewer),
            "claude_reviewer" => Ok(Self::ClaudeReviewer),
            "codex_reviewer" => Ok(Self::CodexReviewer),
            "grok_reviewer" => Ok(Self::GrokReviewer),
            "supervisor" => Ok(Self::Supervisor),
            "post_merge_reviewer" => Ok(Self::PostMergeReviewer),
            _ => Err(format!("unknown review batch member role: {value}")),
        }
    }
}

impl ReviewBatchMemberRole {
    /// The stage of an AI review this role belongs to. The engine knows the
    /// role when it launches the member, so clients render the stage rather
    /// than inferring it from prompt text or timing.
    pub const fn stage(self) -> ReviewStage {
        match self {
            Self::Supervisor => ReviewStage::Consolidation,
            Self::AgyReviewer
            | Self::ClaudeReviewer
            | Self::CodexReviewer
            | Self::GrokReviewer
            | Self::PostMergeReviewer => ReviewStage::Reviewers,
        }
    }
}

/// Which stage of an AI review a `pr_review` execution is in. Several
/// reviewers run in parallel on the PR head, then one consolidating agent
/// merges their findings into a single review before its verdict is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewStage {
    Reviewers,
    Consolidation,
    Applying,
}

impl ReviewStage {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Reviewers => "reviewers",
            Self::Consolidation => "consolidation",
            Self::Applying => "applying",
        }
    }
}

impl std::fmt::Display for ReviewStage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewStage {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "reviewers" => Ok(Self::Reviewers),
            "consolidation" => Ok(Self::Consolidation),
            "applying" => Ok(Self::Applying),
            _ => Err(format!("unknown review stage: {value}")),
        }
    }
}

/// Per-attempt member state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewBatchMemberStatus {
    Pending,
    Running,
    Reported,
    Failed,
}

impl ReviewBatchMemberStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Reported => "reported",
            Self::Failed => "failed",
        }
    }
}

impl std::fmt::Display for ReviewBatchMemberStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for ReviewBatchMemberStatus {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "reported" => Ok(Self::Reported),
            "failed" => Ok(Self::Failed),
            _ => Err(format!("unknown review batch member status: {value}")),
        }
    }
}

/// Admission-time `delta_rereview` experiment arm persisted on a pre-merge
/// review batch (`NULL` when not enrolled).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeltaRereviewBatchArm {
    Control,
    Treatment,
}

impl DeltaRereviewBatchArm {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::Treatment => "treatment",
        }
    }
}

impl std::fmt::Display for DeltaRereviewBatchArm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for DeltaRereviewBatchArm {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "control" => Ok(Self::Control),
            "treatment" => Ok(Self::Treatment),
            _ => Err(format!("unknown delta_rereview batch arm: {value}")),
        }
    }
}

/// One immutable review target and its classification snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewBatch {
    pub id: String,
    /// Explicit pre-merge re-reviews advance this; automatic starts reuse it.
    #[serde(default = "first_generation")]
    #[builder(default = 1)]
    pub generation: i64,
    pub cycle_root_id: String,
    pub base_sha: String,
    pub classification: ReviewClassification,
    pub created_at: String,
    pub phase: ReviewBatchPhase,
    pub pr_number: i64,
    pub pr_url: String,
    pub status: ReviewBatchStatus,
    pub target_sha: String,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_verdict_proposal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_sha: Option<String>,
    /// Set when this batch was minted by an explicit `bossctl review start`
    /// admission rather than the automatic pre-merge/post-merge path. An
    /// explicit admission is a deliberate request to re-review a specific
    /// head and must never be suppressed as a same-SHA duplicate by the
    /// verdict applier's replay guard, even when an earlier (automatic or
    /// legacy) pass already reviewed that exact SHA.
    #[serde(default)]
    #[builder(default = false)]
    pub explicit: bool,
    /// The task/revision id this batch's `cycle_root_id` was collapsed
    /// from, when it differs from the root (set for a revision's PR).
    /// `None` means the cycle root itself is the producing item — either
    /// an ordinary task/chore, or a batch that predates this column.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub producing_work_item_id: Option<String>,
    /// True for a one-member pre-merge batch (e.g. a Light-tier delta
    /// re-review with no consolidating supervisor). The sole member submits
    /// `SupervisorVerdict` directly via `boss propose review-verdict` and
    /// moves the batch `collecting -> applying`, while `classification`
    /// retains the PR's whole-PR profile for post-merge eligibility.
    #[serde(default)]
    #[builder(default = false)]
    pub single_reviewer: bool,
    /// Admission-time `delta_rereview` experiment arm persisted with the batch
    /// (`None` when the experiment was not running at admission or for
    /// non-enrolled/explicit starts). Every leaf, supervisor, retry and
    /// restarted execution of a pre-merge batch resolves its `delta_rereview`
    /// arm from this column instead of live flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_rereview_arm: Option<DeltaRereviewBatchArm>,
    /// Visible reason set when a batch's pinned reviewer driver actually
    /// refused at spawn or run time (hard rate limit, auth failure, or credits
    /// exhausted). While `Some`, the batch has released its review-pool
    /// reservation and waits to be re-admitted when the driver recovers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_parked_reason: Option<String>,
    /// Earliest reset or re-probe epoch (UTC seconds) for the refused driver(s)
    /// holding this parked batch, when [`Self::quota_parked_reason`] is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_parked_until: Option<i64>,
}

fn first_generation() -> i64 {
    1
}

/// Configured two-driver pre-merge reviewer pair.
///
/// Slot order is preserved on disk. Both slots must be distinct registered
/// review-capable drivers (`agy`, `claude`, `codex`). Defaults to claude then
/// codex. Light single-reviewer batches always use Claude and ignore the pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewDrivers {
    pub drivers: [String; 2],
}

impl ReviewDrivers {
    pub fn new(first: impl Into<String>, second: impl Into<String>) -> Self {
        Self {
            drivers: [first.into(), second.into()],
        }
    }
}

impl Default for ReviewDrivers {
    fn default() -> Self {
        Self::new("claude", "codex")
    }
}

/// One persisted reviewer or supervisor attempt within a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, bon::Builder)]
#[builder(on(String, into))]
pub struct ReviewBatchMember {
    pub id: String,
    pub batch_id: String,
    pub attempt: i64,
    pub created_at: String,
    pub provider_effort: String,
    pub requested_driver: String,
    pub resolved_model: String,
    pub role: ReviewBatchMemberRole,
    pub status: ReviewBatchMemberStatus,
    pub updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_proposal_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_at: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_maps_to_the_expected_model_tier() {
        assert_eq!(ReviewProfile::Light.model_tier(), ReviewModelTier::Fast);
        assert_eq!(ReviewProfile::Standard.model_tier(), ReviewModelTier::Balanced);
        assert_eq!(ReviewProfile::Deep.model_tier(), ReviewModelTier::Strong);
    }

    #[test]
    fn review_batch_discriminators_round_trip() {
        assert_eq!("pre_merge".parse(), Ok(ReviewBatchPhase::PreMerge));
        assert_eq!("supervising".parse(), Ok(ReviewBatchStatus::Supervising));
        assert_eq!("agy_reviewer".parse(), Ok(ReviewBatchMemberRole::AgyReviewer));
        assert_eq!("grok_reviewer".parse(), Ok(ReviewBatchMemberRole::GrokReviewer));
        assert_eq!("reported".parse(), Ok(ReviewBatchMemberStatus::Reported));
        assert_eq!("consolidation".parse(), Ok(ReviewStage::Consolidation));
        assert_eq!("applying".parse(), Ok(ReviewStage::Applying));
        assert_eq!(ReviewStage::Applying.as_str(), "applying");
        assert_eq!(ReviewBatchMemberRole::AgyReviewer.leaf_driver_slug(), Some("agy"));
        assert_eq!(
            ReviewBatchMemberRole::from_leaf_driver_slug("agy"),
            Some(ReviewBatchMemberRole::AgyReviewer)
        );
        assert_eq!(
            ReviewDrivers::default().drivers,
            ["claude".to_owned(), "codex".to_owned()]
        );
    }

    #[test]
    fn only_the_supervisor_role_is_the_consolidation_stage() {
        assert_eq!(ReviewBatchMemberRole::Supervisor.stage(), ReviewStage::Consolidation);
        for role in [
            ReviewBatchMemberRole::AgyReviewer,
            ReviewBatchMemberRole::ClaudeReviewer,
            ReviewBatchMemberRole::CodexReviewer,
            ReviewBatchMemberRole::GrokReviewer,
            ReviewBatchMemberRole::PostMergeReviewer,
        ] {
            assert_eq!(role.stage(), ReviewStage::Reviewers);
        }
    }
}
