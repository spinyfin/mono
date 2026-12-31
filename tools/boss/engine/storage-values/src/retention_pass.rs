//! Vocabulary of an on-demand retention pass, shared by the engine code that
//! runs one and the operator API that requests it.

/// One of the five retention passes an operator can run on demand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetentionPassTarget {
    Executions,
    Attachments,
    CodexHomes,
    GrokHomes,
    AgyHomes,
}

/// The knobs shared by the retention passes. Values irrelevant to a target
/// are ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPassPolicy {
    pub max_age_secs: i64,
    pub max_total_bytes: u64,
    pub keep_per_work_item: u32,
}

/// Superset of the per-target pass counts returned to the caller.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, bon::Builder)]
pub struct RetentionPassReport {
    pub scanned: u64,
    pub deleted: u64,
    pub deleted_bytes: u64,
    pub skipped_live: u64,
    pub kept_in_policy: u64,
    pub errors: u64,
    pub already_absent: u64,
    pub kept_for_transcripts: u64,
    pub kept_for_transcripts_bytes: u64,
    pub reclaimed_rows: u64,
    pub deleted_blobs: u64,
    pub reclaimed_bytes: u64,
    pub orphans_deleted: u64,
    pub driver_homes_reclaimed: u64,
}
