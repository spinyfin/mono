// Feature flag `worker_shell_single_registration`. See the crate README, "Adding a flag".

use crate::FeatureFlagSpec;

/// Key of the worker shell single-registration flag.
pub const WORKER_SHELL_SINGLE_REGISTRATION_FLAG: &str = "worker_shell_single_registration";

/// Position in the debug pane; lower sorts first, ties break by name.
pub const RANK: u32 = 1048;

pub const SPEC: FeatureFlagSpec = FeatureFlagSpec {
    name: WORKER_SHELL_SINGLE_REGISTRATION_FLAG,
    description: "Register worker process ownership with Python once per worker command and \
         leave a shell-only ownership stamp in nested shells instead of running Python in every \
         nested bash/zsh startup. DEFAULT ON. Kill switch: set false with `bossctl flags set \
         worker_shell_single_registration false` to restore per-shell Python registration on \
         the next worker spawn.",
    category: "worker",
    default_enabled: true,
    capability_id: None,
};
