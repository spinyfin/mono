//! Default retention bounds shared by the engine passes and `bossctl --help`.
//!
//! The engine's retention crates re-export these constants under their
//! historical names, so the command-line defaults and the policy an engine
//! pass applies cannot drift apart.

pub mod home {
    /// Default retention window shared by the driver-home sweeps.
    pub const DEFAULT_MAX_AGE_DAYS: u64 = 14;
    /// Default total-bytes backstop shared by the driver-home sweeps.
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;
}

pub mod attachments {
    /// Default retention window for stored evidence.
    pub const DEFAULT_MAX_AGE_DAYS: u64 = 90;
    /// Default total-bytes backstop across retained blobs.
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
}

pub mod execution {
    /// Default age bound for pruning terminal `work_executions` rows.
    pub const DEFAULT_MAX_AGE_SECS: i64 = 14 * 24 * 60 * 60;
    /// Default diagnostics floor per work item.
    pub const DEFAULT_KEEP_PER_WORK_ITEM: u32 = 5;
}
