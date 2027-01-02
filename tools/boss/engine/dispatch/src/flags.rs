//! Typed kill switches owned by the dispatch coordinator.

use boss_feature_flags::{FlagDate, KillSwitch};

boss_feature_flags::declare_flags! {
    pub const PRE_BRIEF_LAUNCH_RETRY: KillSwitch = KillSwitch {
        name: "pre_brief_launch_retry",
        description: "Retry a stopped worker launch only when the launcher proves no brief paste was attempted, using the existing pre-start counter and backoff. Off restores terminal spawn failures.",
        category: "workers",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };

    /// Bound how many workers may be starting at once. Off starts every row
    /// that has a free slot immediately, as the pools and the per-repo lease
    /// bound allow.
    pub const WORKER_START_PACING: KillSwitch = KillSwitch {
        name: "worker_start_pacing",
        category: "dispatch",
        description: "Let only a few workers be starting at once and hold the rest of the queue until one finishes, so a large backlog does not miss the worker start deadlines. DEFAULT ON. Kill switch: set false to start every worker with a free slot immediately.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 1),
    };

    /// Raise the engine's soft open-file limit at startup. Off leaves the
    /// inherited limit, effective from the next engine start.
    pub const WORKER_FILE_LIMIT_HEADROOM: KillSwitch = KillSwitch {
        name: "worker_file_limit_headroom",
        category: "dispatch",
        description: "Raise the engine's soft open-file limit at startup, so the engine, the tmux server it starts and the workers have room for a large number of workers. DEFAULT ON. Kill switch: set false to keep the inherited limit from the next engine start.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 1),
    };
}
