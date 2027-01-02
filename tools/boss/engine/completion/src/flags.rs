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
    pub const PIN_EXECUTION_PR_HEAD_START: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "pin_execution_pr_head_start",
        category: "completion",
        description: "Freeze the bound PR starting commit once a worker has spawned, so later Stop handling cannot replace it. Off restores a fresh start on every pre-start retry; rows already pinned stay immutable.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
    };
}
