/// Historical key of the Claude-only ranged-read experiment, dropped on
/// 2026-12-23 after treated runs took more rounds and tokens. No flags or lane
/// remain; recorded arms still read through `boss cost experiment ranged_reads`.
pub const RANGED_READS_EXPERIMENT: &str = "ranged_reads";

/// Historical split companion of [`RANGED_READS_EXPERIMENT`]. Stale persisted
/// entries are ignored and cannot reactivate the experiment.
pub const RANGED_READS_AB_SPLIT_FLAG: &str = "ranged_reads_ab_split";
