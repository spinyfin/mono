//! Feature flags owned by `boss-engine-driver`.

use boss_feature_flags::{FlagDate, KillSwitch};

boss_feature_flags::declare_flags! {
    pub const COMPOSER_FRAME_READINESS: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "composer_frame_readiness",
        description: "Recognize Antigravity's empty bordered composer when its shortcut hint is missing. Off restores footer-only initial-brief readiness for new launches.",
        category: "workers",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };

    /// Run all armed Codex PreToolUse guards in one Python runner process per tool call.
    pub const CODEX_SINGLE_PROCESS_GUARD_CHAIN: KillSwitch = KillSwitch {
        name: "codex_single_process_guard_chain",
        category: "worker",
        description: "Run all armed Codex PreToolUse guards in one Python runner process per tool \
             call instead of one shell + hash-check Python + trace shim + guard interpreter per \
             guard. DEFAULT ON. Kill switch: set false with `bossctl flags set \
             codex_single_process_guard_chain false` to restore per-guard wrappers on the next \
             worker spawn.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 1),
    };

    /// Register worker process ownership with Python once per worker command.
    pub const WORKER_SHELL_SINGLE_REGISTRATION: KillSwitch = KillSwitch {
        name: "worker_shell_single_registration",
        category: "worker",
        description: "Register worker process ownership with Python once per worker command and \
             leave a shell-only ownership stamp in nested shells instead of running Python in every \
             nested bash/zsh startup. DEFAULT ON. Kill switch: set false with `bossctl flags set \
             worker_shell_single_registration false` to restore per-shell Python registration on \
             the next worker spawn.",
        default_enabled: true,
        capability_id: None,
        added_on: FlagDate::new(2027, 1, 1),
    };
}

pub fn store_for_path(path: std::path::PathBuf) -> boss_feature_flags::FeatureFlagsStore {
    let mut flags = boss_feature_flags::REGISTRY.clone();
    for entry in FLAG_DECLARATION.entries {
        flags.push(entry.spec.clone());
        flags.extend(entry.companion.clone());
    }
    boss_feature_flags::FeatureFlagsStore::with_registries(
        path,
        flags,
        boss_feature_flags::EXPERIMENT_REGISTRY.clone(),
    )
}