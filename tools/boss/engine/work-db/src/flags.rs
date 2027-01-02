//! Typed flags owned by work-db.
boss_feature_flags::declare_flags! {
    /// Accept durable engine-verified push evidence from repair runs that later failed.
    pub const MERGE_INTENT_FAILED_REPAIR_PUSH_EVIDENCE: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "merge_intent_failed_repair_push_evidence",
        category: "merge",
        description: "Accept durable engine-verified push records from automatic repair runs when deciding whether a merge request's PR head is accounted for, even if the repair run later failed. DEFAULT ON. Turn off to stop push verification and its GitHub reads, ignore stored push evidence in completion and nudges, restore completed-only merge accounting, and restore the previous moot-revision retirement order. Repair blockers always remain binding.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
    };
    /// Treat runs that end with an owner question as neutral instead of failed.
    pub const OWNER_QUESTION_NEUTRAL_RUN: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "owner_question_neutral_run",
        category: "coordinator",
        description: "Treat runs ending with an owner question as neutral (terminal_cause = 'awaiting_owner_answer') instead of failed runs in failure streaks, restart/churn limits, and Sol escalation. DEFAULT ON. Turn off to stop recording the cause/waiting text and count existing awaiting_owner_answer rows again.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
    pub const RUNBOOK_SURFACE: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "runbook_surface",
        description: "Enable runbook checks, active-build polling, RunbookService, navigator projections and automatic human-task completion. Off restores manual human tasks and stops runbook operations.",
        category: "work",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}

pub(crate) fn enabled(conn: &crate::Connection) -> crate::Result<bool> {
    crate::placement_switch::enabled(conn, RUNBOOK_SURFACE.name)
}

pub(crate) fn merge_intent_failed_repair_push_evidence_enabled(conn: &crate::Connection) -> crate::Result<bool> {
    crate::placement_switch::enabled(conn, MERGE_INTENT_FAILED_REPAIR_PUSH_EVIDENCE.name)
}

impl crate::WorkDb {
    /// Called at startup and on runtime flag changes; invalidates board snapshots.
    pub fn set_merge_intent_failed_repair_push_evidence(&self, enabled: bool) -> crate::Result<()> {
        crate::placement_switch::set(self, MERGE_INTENT_FAILED_REPAIR_PUSH_EVIDENCE.name, enabled)
    }

    pub fn merge_intent_failed_repair_push_evidence_enabled(&self) -> crate::Result<bool> {
        let conn = self.connect()?;
        merge_intent_failed_repair_push_evidence_enabled(&conn)
    }

    /// Called at startup and on runtime flag changes; invalidates board snapshots.
    pub fn set_runbook_surface(&self, enabled: bool) -> crate::Result<()> {
        crate::placement_switch::set(self, RUNBOOK_SURFACE.name, enabled)
    }

    /// Check before every external check, polling tick or RunbookService request.
    /// Mutations also recheck inside their transaction to reject late results.
    pub fn require_runbook_surface(&self) -> crate::Result<()> {
        let conn = self.connect()?;
        anyhow::ensure!(enabled(&conn)?, "runbook surface is disabled");
        Ok(())
    }
}
