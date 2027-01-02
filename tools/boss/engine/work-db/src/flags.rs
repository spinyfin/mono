//! Shared shutoff for runbook storage, checks, polling and RPC services.
boss_feature_flags::declare_flags! {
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
}
