//! Driver-home retention types shared by the engine sweep and `bossctl`.

/// Names the driver-home sweeps print for each harness.
pub mod home_display_labels {
    pub const CODEX: &str = "Codex";
    pub const GROK: &str = "Grok";
    pub const AGY: &str = crate::DRIVER_SLUG_AGY;
    pub const OPENCODE: &str = "opencode";
    pub const KIRO: &str = "Kiro";
}

/// Counts from one retention pass (either a single harness or aggregated
/// across all harnesses).
#[derive(Debug, Default, PartialEq, Eq, serde::Serialize, bon::Builder)]
pub struct HomeRetentionSweepOutcome {
    #[builder(default)]
    pub scanned: u64,
    #[builder(default)]
    pub deleted: u64,
    #[builder(default)]
    pub deleted_bytes: u64,
    #[builder(default)]
    pub skipped_live: u64,
    #[builder(default)]
    pub kept_in_policy: u64,
    #[builder(default)]
    pub errors: u64,
    #[builder(default)]
    pub already_absent: u64,
    #[builder(default)]
    pub kept_for_transcripts: u64,
    #[builder(default)]
    pub kept_for_transcripts_bytes: u64,
}

impl HomeRetentionSweepOutcome {
    /// Add another pass's counts to this one.
    pub fn accumulate(&mut self, other: &Self) {
        self.scanned += other.scanned;
        self.deleted += other.deleted;
        self.deleted_bytes += other.deleted_bytes;
        self.skipped_live += other.skipped_live;
        self.kept_in_policy += other.kept_in_policy;
        self.errors += other.errors;
        self.already_absent += other.already_absent;
        self.kept_for_transcripts += other.kept_for_transcripts;
        self.kept_for_transcripts_bytes += other.kept_for_transcripts_bytes;
    }
}
