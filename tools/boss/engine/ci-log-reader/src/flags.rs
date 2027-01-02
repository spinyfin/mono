//! Runtime control for CI log classification.

boss_feature_flags::declare_flags! {
    pub const CI_REMOTE_EXECUTOR_CONNECT_FAILURE: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "ci_remote_executor_connect_failure",
        description: "Classify the CI setup script's terminal remote executor connection failure \
            (`[ci-env] error: the remote executor at <host> port <port> did not accept a connection \
            within <n>s after a <n>s retry window`) as `remote_execution_unavailable` infrastructure \
            so `bossctl ci log`, `bossctl ci retry`, and pre-dispatch infra triage treat it as \
            retryable within existing limits. Transient `retrying in` lines are ignored. \
            DEFAULT ON. Kill switch: set off (`bossctl flags set ci_remote_executor_connect_failure \
            off`) to restore the previous `indeterminate` classification with no restart or DB edit.",
        category: "ci",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2026, 12, 31),
    };
}
