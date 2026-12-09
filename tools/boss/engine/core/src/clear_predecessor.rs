//! Explicit operator recovery of a predecessor-preservation hold.

use anyhow::{Context, Result, ensure};
use boss_engine_recovery::execution_bookmark::WorkspaceTipSource;
use boss_engine_storage_values::dispatch_wait::DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION;
use boss_execution_contracts::HostAdapter;
use boss_protocol::{ExecutionStatus, WorkExecution};

use crate::startup_pane_reconcile::{PanePresence, PanePresenceOracle};
use crate::work::WorkDb;
use crate::workspace_lease_release::{
    LeaseReleaseOutcome, NoPreservation, Occupancy, OwningHostOccupancy, PaneStatus, ReleaseEvidence, TerminalCause,
    WorkspaceOccupancy, apply_release, remote_cleanup_occupancy,
};

/// Select the actual blocker, rejecting stale or ambiguous wait metadata.
pub fn predecessor(db: &WorkDb, work_item_id: &str) -> Result<(WorkExecution, WorkExecution)> {
    let waiting: Vec<_> = db
        .list_executions(Some(work_item_id))?
        .into_iter()
        .filter(|row| {
            row.status == ExecutionStatus::Ready
                && row.dispatch_wait_reason.as_deref() == Some(DISPATCH_WAIT_REASON_AWAITING_PREDECESSOR_PRESERVATION)
        })
        .collect();
    ensure!(
        waiting.len() == 1,
        "expected one ready execution waiting on predecessor preservation; found {}",
        waiting.len()
    );
    let successor = waiting.into_iter().next().expect("one waiting execution");
    let predecessor = db
        .recovery_predecessor_holding_lease(&successor)?
        .context("no recovery predecessor still holds a workspace lease; retry normal dispatch")?;
    if let Some(id) = successor.dispatch_wait_blocker_id.as_deref() {
        ensure!(
            id == predecessor.id,
            "recorded wait blocker {id} does not match recovery predecessor {}",
            predecessor.id
        );
    }
    ensure!(
        predecessor.work_item_id == successor.work_item_id && predecessor.kind == successor.kind,
        "recorded predecessor does not belong to this recovery chain"
    );
    Ok((successor, predecessor))
}

/// Preserve before clearing the existing dispatch fence. Errors never authorize
/// discarding work; the flag applies only to a provably missing working copy.
pub async fn clear(
    db: &WorkDb,
    successor: &WorkExecution,
    adapter: &dyn HostAdapter,
    panes: &dyn PanePresenceOracle,
    occupancy: &dyn WorkspaceOccupancy,
    actor: &str,
    discard_missing: bool,
) -> Result<String> {
    let (waiting, prior) = predecessor(db, &successor.work_item_id)?;
    ensure!(
        waiting.id == successor.id,
        "waiting execution changed; retry the command"
    );
    let identity = format!(
        "predecessor {}; workspace {}; lease {}",
        prior.id,
        prior.workspace_path.as_deref().unwrap_or("(unrecorded)"),
        prior.cube_lease_id.as_deref().unwrap_or("(unrecorded)")
    );
    Recovery::builder()
        .db(db)
        .successor(&waiting)
        .prior(&prior)
        .adapter(adapter)
        .panes(panes)
        .occupancy(occupancy)
        .actor(actor)
        .discard_missing(discard_missing)
        .build()
        .run()
        .await
        .with_context(|| identity.clone())
        .map(|detail| format!("{identity}\n{detail}"))
}

#[derive(bon::Builder)]
#[builder(on(String, into))]
struct Recovery<'a> {
    db: &'a WorkDb,
    successor: &'a WorkExecution,
    prior: &'a WorkExecution,
    adapter: &'a dyn HostAdapter,
    panes: &'a dyn PanePresenceOracle,
    occupancy: &'a dyn WorkspaceOccupancy,
    actor: &'a str,
    discard_missing: bool,
}

impl Recovery<'_> {
    async fn dead(&self) -> Result<()> {
        ensure!(
            self.db.get_execution(&self.prior.id)?.status.is_terminal(),
            "predecessor is still running"
        );
        let presence = self.panes.pane_presence(&self.prior.id).await;
        ensure!(
            presence == PanePresence::Absent,
            "predecessor has a live pane or unconfirmed pane liveness: {presence:?}"
        );
        if self.adapter.host_id() == "local" {
            if let Some(pid) = self.db.latest_local_shell_pid_for_execution(&self.prior.id)? {
                let pid = i32::try_from(pid).context("invalid predecessor worker PID")?;
                ensure!(
                    matches!(
                        crate::dead_pid_sweep::probe_pid(pid),
                        crate::dead_pid_sweep::PidStatus::Dead
                    ),
                    "predecessor worker PID {pid} is live or its death cannot be confirmed"
                );
            }
        } else {
            if let Some(pane) = self.adapter.observe_worker(&self.prior.id).await? {
                ensure!(
                    matches!(
                        pane.life,
                        boss_execution_contracts::WorkerLife::Exited | boss_execution_contracts::WorkerLife::Missing
                    ),
                    "remote predecessor has a live pane or unconfirmed pane liveness: {:?}",
                    pane.life
                );
            }
            let run = self
                .db
                .latest_remote_run_for_execution(&self.prior.id)?
                .context("remote worker identity unavailable")?;
            let pid = run
                .remote_pid
                .context("remote worker PID unavailable; cannot confirm death")?;
            ensure!(
                self.adapter.probe_remote_worker_alive(pid).await? == Some(false),
                "remote predecessor worker PID {pid} is live or its death cannot be confirmed"
            );
        }
        Ok(())
    }

    async fn run(&self) -> Result<String> {
        self.dead().await?;
        let lease = self
            .prior
            .cube_lease_id
            .as_deref()
            .context("predecessor lease already cleared; retry normal dispatch")?;
        ensure!(
            self.db
                .recovery_predecessor_holding_lease(self.successor)?
                .is_some_and(|p| p.id == self.prior.id),
            "recorded wait no longer names the recovery predecessor"
        );
        let workspace = self
            .prior
            .workspace_path
            .as_deref()
            .context("predecessor workspace path unavailable")?;
        let path = std::path::Path::new(workspace);
        let rows = self.adapter.list_workspaces().await?;
        let (source, ownership) = crate::workspace_lease_release::workspace_tip_source_from_listing(
            self.prior,
            self.db.workspace_lease_boundary(&self.prior.id)?,
            self.db.workspace_lease_generation(&self.prior.id)?,
            &rows,
        );
        // Never snapshot a new holder's working copy, even with discard consent.
        ensure!(
            matches!(source, WorkspaceTipSource::Live) || !rows.iter().any(|row| row.workspace_path == path),
            "workspace ownership cannot be confirmed: {ownership}"
        );
        let occupied = if self.adapter.host_id() == "local" {
            match self.occupancy.cleanup(self.db, self.prior) {
                Some(cleanup) => cleanup.await?,
                None => self.occupancy.occupancy(path),
            }
        } else {
            remote_cleanup_occupancy(self.db, self.prior, lease, self.adapter).await
        };
        ensure!(
            occupied == Occupancy::Empty,
            "workspace is occupied or occupancy is unconfirmed: {occupied:?}"
        );
        let record = self
            .db
            .preservation_source(&self.prior.id)?
            .context("predecessor recovery record unavailable")?;
        let old_tip = self.db.preserved_tip(&self.prior.id)?;
        let outcome = self
            .adapter
            .confirm_workspace_recovery_from(
                &record,
                path,
                old_tip.as_ref(),
                self.prior.started_epoch().or_else(|| self.prior.created_epoch()),
                WorkspaceTipSource::Operator {
                    discard_missing: self.discard_missing,
                    require_missing: !matches!(source, WorkspaceTipSource::Live),
                },
            )
            .await?;
        ensure!(
            outcome.inspect.is_none(),
            "preservation needs inspection: {:?}; predecessor hold retained",
            outcome.inspect
        );
        if let Some(tip) = &outcome.tip {
            self.db.record_preserved_tip(&self.prior.id, tip)?;
        } else {
            self.db.clear_preserved_tip(&self.prior.id)?;
        }
        self.dead().await?;
        let tip_detail =
            outcome
                .tip
                .as_ref()
                .map(|tip| tip.commit_id.as_str())
                .unwrap_or(if outcome.discarded_missing_workspace {
                    "no previously preserved tip"
                } else {
                    "no unpublished changes"
                });
        let detail = format!(
            "{}; preserved tip: {tip_detail}",
            if outcome.discarded_missing_workspace {
                "explicitly discarded missing predecessor working copy"
            } else {
                "preserved predecessor working copy"
            },
        );
        // Record the audit row before the lease fence write so a crash cannot
        // lose the record of an explicit discard. The completion event records
        // the release.
        self.db.record_reconcile_audit(
            &self.prior.work_item_id,
            boss_engine_utils::epoch_time::now_epoch_secs(),
            &format!(
                "clear-predecessor by {}: execution {}; workspace {workspace}; lease {lease}; {detail}",
                self.actor, self.prior.id
            ),
        )?;
        crate::audit::record_event(
            "predecessor_preservation_satisfied",
            &serde_json::json!({
                "actor": self.actor, "execution_id": self.prior.id, "successor_id": self.successor.id,
                "workspace": workspace, "lease_id": lease, "preservation": outcome,
            }),
        );
        let held = rows.iter().any(|row| row.lease_id.as_deref() == Some(lease));
        let remote_occupancy = OwningHostOccupancy(occupied);
        let released = apply_release(
            self.db,
            self.prior,
            lease,
            ReleaseEvidence {
                cause: TerminalCause::Inferred,
                pane: PaneStatus::Gone,
                occupancy: if self.adapter.host_id() == "local" {
                    self.occupancy
                } else {
                    &remote_occupancy
                },
                preservation: &NoPreservation,
            },
            async {
                if held {
                    self.adapter.release_workspace(lease).await
                } else {
                    Ok(())
                }
            },
        )
        .await;
        ensure!(
            matches!(released, LeaseReleaseOutcome::Released),
            "preservation completed but lease release did not complete: {released:?}"
        );
        crate::audit::record_event(
            "predecessor_wait_cleared",
            &serde_json::json!({
                "actor": self.actor, "execution_id": self.prior.id, "successor_id": self.successor.id,
                "workspace": workspace, "lease_id": lease, "preservation": outcome,
            }),
        );
        Ok(format!(
            "{detail}; lease released. Successor {} will proceed through normal dispatch.",
            self.successor.id
        ))
    }
}
