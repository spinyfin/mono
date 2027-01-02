/// Historical key of the Claude and Codex blocking-waits experiment, dropped
/// on 2026-12-30 after treated families used more tokens, took longer to merge,
/// and merged less often. No flags or lane remain; recorded arms still read
/// through `boss cost experiment blocking_waits`.
pub const BLOCKING_WAITS_EXPERIMENT: &str = "blocking_waits";

/// Historical split companion of [`BLOCKING_WAITS_EXPERIMENT`]. Stale persisted
/// entries are ignored and cannot reactivate the experiment.
pub const BLOCKING_WAITS_AB_SPLIT_FLAG: &str = "blocking_waits_ab_split";
