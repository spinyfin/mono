//! Typed flags owned by work-db.
boss_feature_flags::declare_flags! {
    pub const DOC_ONLY_MANIFEST_PAIRING: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "doc_only_manifest_pairing",
        category: "review",
        description: "Count paired questions manifests as documentation, prefer their documents, and hide obsolete automatic guides for doc-only PRs. DEFAULT ON. Off restores Markdown-only guide admission, the previous reviewer rubric and document selection, and existing guide visibility.",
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
    /// Keep a tested merge-queue repair valid when `main` moves after its CI ran.
    pub const QUEUE_REPAIR_ACCEPTS_ADVANCED_MAIN: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "queue_repair_accepts_advanced_main",
        category: "merge",
        description: "Accept a merge-queue repair whose head CI passed when main has since advanced, provided the head includes the failed queue build's base and GitHub reports the PR mergeable, and queue it without a base-freshness update. DEFAULT ON. Turn off to require the head to be based on current main again.",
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
    /// Rank `high` work ahead of dispatch class in the ready queue.
    pub const HIGH_PRIORITY_DISPATCH_FIRST: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "high_priority_dispatch_first",
        category: "coordinator",
        description: "Dispatch high-priority work straight after critical work, ahead of dispatch class, so it does not wait behind conflict, CI and review fixes for other PRs. Applies to the ready queue, admission and displacement, not to the review, automation or progression pools. DEFAULT ON. Turn off to order by dispatch class before priority.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
    };
    pub const SCOPED_BOARD_REFRESH: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "scoped_board_refresh",
        description: "Refresh only the board cards a change affects when a project, dependency, \
             attention, idea, planner run, review batch or automation is written, and re-read a \
             waiting card only when its wait changed. DEFAULT ON. OFF restores a complete board \
             rebuild for each of those writes and a full re-read of every waiting card.",
        category: "board",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2026, 12, 31),
    };

    /// Collect `boss propose design-question` into the design's attention
    /// group and gate answer collection/withdrawal on the submission boundary.
    pub const DESIGN_QUESTION_CARDS: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "design_question_cards",
        description: "Collect design questions from `boss propose design-question`, hold recovery, \
             dismissal and actioning until the submitting run finishes with an open design PR, \
             require the open design PR instead of falling back to a new design task, and withdraw \
             dropped open questions from complete snapshots. DEFAULT ON. Turn off to emit the \
             legacy `.attentions.json` prompt instruction, disable withdrawal and revision-time PR \
             scans, skip collection-boundary gates, and restore the design-task fallback while \
             keeping additive intake.",
        category: "work",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 2),
    };
    /// Unpinned OpenRouter work over the worker maximum overflows onto remaining
    /// eligible drivers. Off restores waiting at the OpenRouter maximum.
    pub const OPENROUTER_CONCURRENCY_OVERFLOW: boss_feature_flags::KillSwitch = boss_feature_flags::KillSwitch {
        name: "openrouter_concurrency_overflow",
        category: "dispatch",
        description: "Overflow unpinned OpenRouter work onto remaining eligible drivers when OpenRouter is at its worker maximum. DEFAULT ON. Turn off to restore waiting at the OpenRouter maximum; Kiro and Bedrock overflow, caps, budgets and traffic shares are unchanged.",
        default_enabled: true,
        capability_id: None,
        added_on: boss_feature_flags::FlagDate::new(2027, 1, 1),
    };
}

pub(crate) fn enabled(conn: &crate::Connection) -> crate::Result<bool> {
    crate::placement_switch::enabled(conn, RUNBOOK_SURFACE.name)
}

impl crate::WorkDb {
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

    /// Mirror of `openrouter_concurrency_overflow`. Off restores waiting at the
    /// OpenRouter worker maximum for unpinned work.
    pub fn set_openrouter_concurrency_overflow(&self, enabled: bool) -> crate::Result<()> {
        self.set_metadata(OPENROUTER_CONCURRENCY_OVERFLOW.name, &enabled.to_string())
    }
}
