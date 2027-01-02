//! Runtime kill switches owned by merge-intent review.

boss_feature_flags::declare_flags! {
    /// Keep a standing merge request active when an out-of-scope automatic
    /// repair only fixes a test target that also failed on `main` or an
    /// independent PR.
    pub const MERGE_INTENT_BROKEN_MAIN_TEST_EXCEPTION: boss_feature_flags::KillSwitch =
        boss_feature_flags::KillSwitch {
            name: boss_protocol::MERGE_INTENT_BROKEN_MAIN_TEST_EXCEPTION_FLAG,
            category: "merge",
            description: "Keep a standing merge request active when an out-of-scope automatic repair only fixes a test target with engine-owned failure evidence on main or an independent PR, pending explicit delta-review confirmation. DEFAULT ON: set false to restore ending all out-of-scope repairs immediately as repair_outside_scope without reading CI logs.",
            default_enabled: true,
            capability_id: None,
            added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
        };
}
