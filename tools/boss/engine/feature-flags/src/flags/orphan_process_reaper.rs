// Feature flags controlling the orphan-process reaper and Claude scratch-tree
// sweeper (`tools/boss/docs/run-process-teardown.md`).
//
// Process killing and scratch-tree deletion have separate controls so either
// can be downgraded to log-only or disabled independently at runtime. Each
// control resolves to three modes:
//   - `off`: enable flag is `false` (neither scans nor logs).
//   - `log-only`: enable flag is `true` and enforce flag is `false` (records
//     every candidate process/path in `engine-trace.jsonl` and acts on none).
//   - `enforce`: enable flag is `true` and enforce flag is `true` (the default:
//     kills verified orphan processes / deletes unoccupied `.removing-*`
//     scratch trees).

use crate::FeatureFlagSpec;

pub const ORPHAN_PROCESS_REAPER_FLAG: &str = "orphan_process_reaper";
pub const ORPHAN_PROCESS_REAPER_ENFORCE_FLAG: &str = "orphan_process_reaper_enforce";
pub const ORPHAN_SCRATCH_TREE_SWEEP_FLAG: &str = "orphan_scratch_tree_sweep";
pub const ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG: &str = "orphan_scratch_tree_sweep_enforce";

pub const RANK: u32 = 1100;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: ORPHAN_PROCESS_REAPER_FLAG,
    description: "Enable the orphan-process reaper (`orphan_reaper.rs`). Defaults to enforce mode \
         alongside `orphan_process_reaper_enforce = true`. Set `orphan_process_reaper_enforce = false` \
         for log-only dry-run auditing in `engine-trace.jsonl` (`target = \"boss_engine::orphan_reaper\"`), \
         or set this flag false to turn scanning off completely.",
    category: "cleanup",
    default_enabled: true,
    capability_id: None,
};

pub const COMPANIONS: &[(u32, FeatureFlagSpec)] = &[
    (
        1101,
        FeatureFlagSpec {
            name: ORPHAN_PROCESS_REAPER_ENFORCE_FLAG,
            description: "Enforce mode for `orphan_process_reaper` (`SIGTERM` then `SIGKILL` on verified \
                 orphan processes via `boss-worker-processes` for finished runs and `workspace_procs` for \
                 staged `.removing-*` directories). Defaults ON; set false to downgrade to log-only mode. \
                 Has no effect while `orphan_process_reaper` is off.",
            category: "cleanup",
            default_enabled: true,
            capability_id: None,
        },
    ),
    (
        1102,
        FeatureFlagSpec {
            name: ORPHAN_SCRATCH_TREE_SWEEP_FLAG,
            description: "Enable the staged-removal Claude scratch-tree sweeper (`orphan_reaper.rs`). \
                 Defaults to enforce mode alongside `orphan_scratch_tree_sweep_enforce = true`. Set \
                 `orphan_scratch_tree_sweep_enforce = false` for log-only auditing of unoccupied \
                 `.removing-*` `/tmp/claude-<uid>/<slug>/` paths, or set this flag false to turn scanning off.",
            category: "cleanup",
            default_enabled: true,
            capability_id: None,
        },
    ),
    (
        1103,
        FeatureFlagSpec {
            name: ORPHAN_SCRATCH_TREE_SWEEP_ENFORCE_FLAG,
            description: "Enforce mode for `orphan_scratch_tree_sweep` (deletes unoccupied \
                 `/tmp/claude-<uid>/<slug>/` directories of non-reused staged `.removing-*` workspaces). \
                 Independent of `orphan_process_reaper_enforce` so deletion can be downgraded to log-only \
                 without disabling process cleanup. Defaults ON; has no effect while \
                 `orphan_scratch_tree_sweep` is off.",
            category: "cleanup",
            default_enabled: true,
            capability_id: None,
        },
    ),
];
