// Feature flags controlling the orphan-process reaper and Claude scratch-tree
// sweeper (`tools/boss/docs/run-process-teardown.md`).
//
// Process killing and scratch-tree deletion have separate controls so killing
// can be enforced before deletion. Each control resolves to three modes:
//   - `off`: enable flag is `false` (neither scans nor logs).
//   - `log-only`: enable flag is `true` and enforce flag is `false` (the
//     default when enabled: records every candidate process/path in
//     `engine-trace.jsonl` and acts on none of them).
//   - `enforce`: enable flag is `true` and enforce flag is `true` (kills
//     selected orphan processes / deletes unoccupied scratch trees).

use crate::FeatureFlagSpec;

pub const ORPHAN_PROCESS_REAPER_FLAG: &str = "orphan_process_reaper";
pub const ORPHAN_PROCESS_REAPER_ENFORCE_FLAG: &str = "orphan_process_reaper_enforce";
pub const ORPHAN_SCRATCH_TREE_SWEEP_FLAG: &str = "orphan_scratch_tree_sweep";
pub const ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG: &str = "orphan_scratch_tree_sweep_enforce";

pub const RANK: u32 = 1100;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ORPHAN_PROCESS_REAPER_FLAG,
    description: "Enable the orphan-process reaper (`orphan_reaper.rs`). When on with \
         `orphan_process_reaper_enforce` off (the default), runs in log-only mode: records every \
         orphan process it would kill in `engine-trace.jsonl` (`target = \"boss_engine::orphan_reaper\"`) \
         and signals nothing. Set false to turn scanning off completely.",
    category: "cleanup",
    default_enabled: true,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[
    (
        1101,
        FeatureFlagSpec {
            name: ORPHAN_PROCESS_REAPER_ENFORCE_FLAG,
            description: "Switch `orphan_process_reaper` from log-only to enforce mode (`SIGTERM` then \
                 `SIGKILL` on verified orphan processes). Has no effect while `orphan_process_reaper` \
                 is off. DEFAULT OFF so deployment starts in log-only mode.",
            category: "cleanup",
            default_enabled: false,
            capability_id: None,
        },
    ),
    (
        1102,
        FeatureFlagSpec {
            name: ORPHAN_SCRATCH_TREE_SWEEP_FLAG,
            description: "Enable the workspace Claude scratch-tree sweeper (`orphan_reaper.rs`). When on \
                 with `orphan_scratch_tree_sweep_enforce` off (the default), runs in log-only mode: \
                 records every `/tmp/claude-<uid>/<slug>/` path of an unleased/removed workspace it \
                 would delete in `engine-trace.jsonl` and deletes nothing. Set false to turn scanning off.",
            category: "cleanup",
            default_enabled: true,
            capability_id: None,
        },
    ),
    (
        1103,
        FeatureFlagSpec {
            name: ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG,
            description: "Switch `orphan_scratch_tree_sweep` from log-only to enforce mode (deletes \
                 unoccupied `/tmp/claude-<uid>/<slug>/` directories of unleased or removed workspaces). \
                 Independent of `orphan_process_reaper_enforce` so process killing can be enforced \
                 before file deletion. Has no effect while `orphan_scratch_tree_sweep` is off. DEFAULT OFF.",
            category: "cleanup",
            default_enabled: false,
            capability_id: None,
        },
    ),
];
