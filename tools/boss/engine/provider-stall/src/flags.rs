//! Runtime control for moving a rate-limited run to another provider.

boss_feature_flags::declare_flags! {
    pub const PROVIDER_STALL_MOVE: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "provider_stall_move",
        description: "Move an unpinned run to another eligible provider once its provider has refused it \
            for a rate limit and no tool call has completed for 10 minutes (at once when the provider's \
            retry hint is longer), keep that provider off the work item while the limit lasts, and hold \
            the suspected-hang prompt while a run waits on the limit. DEFAULT ON. Kill switch: set off \
            (`bossctl flags set provider_stall_move off`) to restore in-place resumes, same-provider \
            requeues and hang prompts with no restart or DB edit.",
        category: "recovery",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}
