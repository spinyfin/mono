//! Runtime rollback for repeated-stop contribution recovery.
boss_feature_flags::declare_flags! {
    pub const RETAIN_REPAIR_PUSH_EVIDENCE: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "retain_repair_push_evidence",
        category: "completion",
        description: "Reuse a revision's recorded contributed commit at repeated stops only while the PR head matches it. Off restores per-stop push attribution; starting commits remain protected.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}
