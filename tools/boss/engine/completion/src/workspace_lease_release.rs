//! Release a cube workspace lease when a run has provably ended.
//!
//! Cube's 24-hour lease TTL is the backstop for an inferred death whose pane
//! or process occupancy cannot be confirmed. Every other terminal path
//! releases the lease as soon as those gates pass, so a finished run does not
//! hold a 10–20 GiB workspace until TTL.
//!
//! Teardown preserves the workspace's unpublished edits as
//! `preserved/<execution>` in the shared jj store immediately before the
//! release. That step is best effort: a failure raises an inspection warning
//! naming the lease and never keeps the lease held, so a recovery problem
//! cannot strand a workspace. Resume reads those bookmarks, never the
//! originating working copy.
//!
//! This is the release policy shared by completion's teardown and the engine's
//! lease sweeps. Scanning the host for occupying processes, and the sweep that
//! drives it, stay with the engine host layer.

use std::future::Future;
use std::path::Path;

use anyhow::Result;
use boss_protocol::{CreateAttentionItemInput, WorkExecution};

use crate::work::WorkDb;

pub use boss_engine_storage_values::attention_kinds::{
    LEASE_OCCUPANCY_KEPT_ATTENTION_KIND, LEASE_RECOVERY_UNAVAILABLE_ATTENTION_KIND, LEASE_UNRELEASED_ATTENTION_KIND,
};

pub use boss_engine_storage_values::attention_kinds::LEASE_RELEASE_FAILED_ATTENTION_KIND;

pub use boss_engine_storage_values::attention_kinds::UNOWNED_OCCUPANTS_RELEASED_ATTENTION_KIND;

use boss_engine_recovery::execution_bookmark::BoundaryOwnership;
pub use boss_engine_recovery::execution_bookmark::WorkspaceTipSource;
use boss_execution_contracts::{CubeClient, CubeWorkspaceStatus, HostAdapter};

pub use boss_execution_contracts::{
    KeepReason, LeaseReleaseDecision, LeaseReleaseOutcome, Occupancy, PaneStatus, TerminalCause,
};

/// Workspace occupancy probe. Production walks process cwds; tests inject.
pub trait WorkspaceOccupancy: Send + Sync {
    fn occupancy(&self, workspace_path: &Path) -> Occupancy;

    /// Clean detached processes only after pane death is proven. A cwd alone
    /// never authorizes signalling a process.
    fn cleanup<'a>(
        &'a self,
        _db: &'a WorkDb,
        _execution: &'a WorkExecution,
    ) -> Option<std::pin::Pin<Box<dyn Future<Output = Result<Occupancy>> + Send + 'a>>> {
        None
    }

    /// True when the verdict was established on the host that owns a
    /// non-local row's workspace. A probe that only sees the engine host
    /// must not vouch for a remote workspace.
    fn probes_owning_host(&self) -> bool {
        false
    }
}

/// A verdict already established on a remote row's owning host.
pub struct OwningHostOccupancy(pub Occupancy);

impl WorkspaceOccupancy for OwningHostOccupancy {
    fn occupancy(&self, _: &Path) -> Occupancy {
        self.0
    }

    fn probes_owning_host(&self) -> bool {
        true
    }
}

/// Teardown preservation on the execution's owning host. Its outcome never
/// decides whether the lease is released; a failure raises a
/// `preserved_work_needs_inspection` attention item.
#[async_trait::async_trait]
pub trait Preservation: Send + Sync {
    async fn preserve(&self, execution: &WorkExecution, cause: TerminalCause) -> Result<()>;
}

/// Pure policy. Callers still have to perform the cube release and DB clear.
pub fn decide(cause: TerminalCause, pane: PaneStatus, occupancy: Occupancy) -> LeaseReleaseDecision {
    if pane == PaneStatus::Present {
        return LeaseReleaseDecision::Keep(KeepReason::PaneStillPresent);
    }
    match cause {
        TerminalCause::ProvenNeverStarted => LeaseReleaseDecision::Release,
        TerminalCause::Inferred | TerminalCause::ProvenCompleted | TerminalCause::ProvenStopped => match occupancy {
            Occupancy::Empty => LeaseReleaseDecision::Release,
            Occupancy::Occupied => LeaseReleaseDecision::Keep(KeepReason::ProcessInWorkspace),
            Occupancy::Unknown => LeaseReleaseDecision::Keep(KeepReason::OccupancyUnconfirmed),
        },
    }
}

/// Preserve unpublished work through jj on the owning host. A missing record
/// is never evidence of an empty workspace, except for an execution that never
/// started and was never positioned: cube placed everything in that workspace.
pub struct DbPreservation<'a> {
    pub db: &'a WorkDb,
    pub adapter: Option<&'a dyn HostAdapter>,
}

/// A [`DbPreservation`] that asks the owning cube's registry whether this
/// execution still holds its workspace before inferred-death teardown reads
/// the working copy; proven releases skip the registry check.
pub struct CubePreservation<'a> {
    inner: DbPreservation<'a>,
    cube: &'a dyn CubeClient,
}

impl<'a> DbPreservation<'a> {
    pub fn new(db: &'a WorkDb, adapter: Option<&'a dyn HostAdapter>) -> Self {
        Self { db, adapter }
    }

    pub fn with_cube(self, cube: &'a dyn CubeClient) -> CubePreservation<'a> {
        CubePreservation { inner: self, cube }
    }
}

#[async_trait::async_trait]
impl Preservation for DbPreservation<'_> {
    async fn preserve(&self, execution: &WorkExecution, cause: TerminalCause) -> Result<()> {
        self.preserve_workspace(execution, cause, None, None).await
    }
}

#[async_trait::async_trait]
impl Preservation for CubePreservation<'_> {
    async fn preserve(&self, execution: &WorkExecution, cause: TerminalCause) -> Result<()> {
        self.inner
            .preserve_workspace(execution, cause, Some(self.cube), None)
            .await
    }
}

/// Inferred death requires an owning-host registry check. A failed check
/// raises an inspection attention item and does not hold the lease. The workspace is read
/// live only with positive ownership evidence: it still holds this execution's
/// lease, or it is free again and cube's claim counter equals the one recorded
/// for this lease, so no other lease was ever claimed on it. Anything else
/// resolves only at this lease's boundary and never adopts later changes; a
/// free workspace whose counter moved is never snapshotted and unrelated work
/// is never reported. Rewrites of this execution's boundary change are still
/// reported for inspection.
async fn workspace_tip_source(
    execution: &WorkExecution,
    boundary: Option<i64>,
    lease_generation: Option<i64>,
    cube: Option<&dyn CubeClient>,
    adapter: Option<&dyn HostAdapter>,
) -> Result<(WorkspaceTipSource, String)> {
    let workspaces = match cube {
        Some(cube) => cube.list_workspaces().await?,
        None => match adapter {
            Some(adapter) => adapter.list_workspaces().await?,
            None => anyhow::bail!("owning cube unavailable for inferred workspace release"),
        },
    };
    Ok(workspace_tip_source_from_listing(
        execution,
        boundary,
        lease_generation,
        &workspaces,
    ))
}

/// Registry view of an inferred teardown: live only while this execution still
/// holds the lease, or the workspace is free with an unchanged claim counter.
pub fn workspace_tip_source_from_listing(
    execution: &WorkExecution,
    boundary: Option<i64>,
    lease_generation: Option<i64>,
    workspaces: &[CubeWorkspaceStatus],
) -> (WorkspaceTipSource, String) {
    let owned = execution
        .cube_workspace_id
        .as_deref()
        .and_then(|id| workspaces.iter().find(|ws| ws.workspace_id == id))
        .is_some_and(|ws| {
            ws.state == "leased" && execution.cube_lease_id.is_some() && ws.lease_id == execution.cube_lease_id
        });
    if owned {
        return (WorkspaceTipSource::Live, String::new());
    }
    let registered = execution
        .cube_workspace_id
        .as_deref()
        .and_then(|id| workspaces.iter().find(|ws| ws.workspace_id == id));
    // A workspace cube no longer lists cannot be held by anyone either.
    let free = registered.is_none_or(|ws| ws.state == "free");
    let generations = (lease_generation, registered.and_then(|ws| ws.lease_generation));
    let registered_free = registered.is_some_and(|ws| ws.state == "free");
    let sole_holder = registered_free && matches!(generations, (Some(held), Some(now)) if held == now);
    // Cube's claim counter moved: another lease was claimed after this one, so
    // the free workspace carries that holder's leftovers, not this execution's.
    let claimed_since = registered_free && matches!(generations, (Some(held), Some(now)) if held != now);
    if sole_holder {
        return (WorkspaceTipSource::Live, String::new());
    }
    let ownership = format!(
        "workspace {:?}, original lease {:?}, recorded lease generation {:?}, current registry leases: {:?}",
        execution.cube_workspace_id,
        execution.cube_lease_id,
        lease_generation,
        workspaces
            .iter()
            .filter(|ws| execution.cube_workspace_id.as_deref() == Some(ws.workspace_id.as_str()))
            .map(|ws| (&ws.state, &ws.lease_id, ws.lease_generation))
            .collect::<Vec<_>>()
    );
    (
        match boundary {
            Some(unix_millis) => WorkspaceTipSource::LeaseBoundary {
                unix_millis,
                ownership: if free && !claimed_since {
                    BoundaryOwnership::FreeUnproven
                } else {
                    BoundaryOwnership::Reassigned
                },
            },
            None => WorkspaceTipSource::UnknownBoundary,
        },
        ownership,
    )
}

impl DbPreservation<'_> {
    async fn preserve_workspace(
        &self,
        execution: &WorkExecution,
        cause: TerminalCause,
        cube: Option<&dyn CubeClient>,
        workspaces: Option<&[CubeWorkspaceStatus]>,
    ) -> Result<()> {
        // Read-only reviews never preserve or inherit implementation work.
        if execution.kind.never_writes_pr_branch() {
            return Ok(());
        }
        // An execution that never started and was never positioned holds only
        // what cube placed in the workspace: there is no worker work to lose.
        if never_positioned(self.db, execution) {
            return Ok(());
        }
        // The row's source is what teardown needs.
        let record = self
            .db
            .preservation_source(&execution.id)?
            .ok_or_else(|| anyhow::anyhow!("workspace recovery store location is unavailable for preservation"))?;
        let workspace = execution
            .workspace_path
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("workspace path unavailable for preservation"))?;
        let recorded = self.db.preserved_tip(&execution.id)?;
        let since_unix = execution.started_epoch().or_else(|| execution.created_epoch());
        let (tip_source, ownership) = if matches!(cause, TerminalCause::Inferred) {
            match workspaces {
                Some(rows) => workspace_tip_source_from_listing(
                    execution,
                    self.db.workspace_lease_boundary(&execution.id)?,
                    self.db.workspace_lease_generation(&execution.id)?,
                    rows,
                ),
                None => {
                    workspace_tip_source(
                        execution,
                        self.db.workspace_lease_boundary(&execution.id)?,
                        self.db.workspace_lease_generation(&execution.id)?,
                        cube,
                        self.adapter,
                    )
                    .await?
                }
            }
        } else {
            (WorkspaceTipSource::Live, String::new())
        };
        let mut outcome = if let Some(adapter) = self.adapter {
            adapter
                .confirm_workspace_recovery_from(
                    &record,
                    Path::new(workspace),
                    recorded.as_ref(),
                    since_unix,
                    tip_source,
                )
                .await?
        } else if record.host_id != "local" {
            anyhow::bail!("owning host adapter is unavailable for remote preservation");
        } else {
            boss_engine_recovery::execution_bookmark::preserve_from(
                &boss_engine_recovery::execution_bookmark::LocalJj,
                &record,
                Path::new(workspace),
                recorded.as_ref(),
                since_unix,
                tip_source,
            )
            .await?
        };
        if let Some(inspect) = outcome.inspect.as_mut() {
            inspect.reason.push_str(&format!("; {ownership}"));
        }
        match &outcome.tip {
            Some(tip) => self.db.record_preserved_tip(&execution.id, tip)?,
            None => self.db.clear_preserved_tip(&execution.id)?,
        }
        if let Some(inspect) = outcome.inspect {
            raise_inspect_attention(self.db, execution, inspect);
        }
        Ok(())
    }
}

/// The execution never ran a worker and no recovery record was written for
/// it, so its workspace holds nothing that cube did not place there.
pub fn never_positioned(db: &WorkDb, execution: &WorkExecution) -> bool {
    execution.started_at.is_none() && matches!(db.preservation_source(&execution.id), Ok(None))
}

/// The directory is positively known not to exist (not merely unreadable).
pub fn workspace_provably_absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// Evidence supplied by the caller, separately from lease identity.
pub struct ReleaseEvidence<'a> {
    pub cause: TerminalCause,
    pub pane: PaneStatus,
    pub occupancy: &'a dyn WorkspaceOccupancy,
    pub preservation: &'a dyn Preservation,
}

/// Always-empty occupancy, for proven-death paths that do not scan.
pub struct EmptyOccupancy;

impl WorkspaceOccupancy for EmptyOccupancy {
    fn occupancy(&self, _: &Path) -> Occupancy {
        Occupancy::Empty
    }
}

/// Always-occupied occupancy, for tests that inject a process in the workspace.
pub struct OccupiedOccupancy;

impl WorkspaceOccupancy for OccupiedOccupancy {
    fn occupancy(&self, _: &Path) -> Occupancy {
        Occupancy::Occupied
    }
}

/// Release `lease_id` for `execution` when [`decide`] says so, after one
/// best-effort teardown preservation. Cube is claimed with a compare-and-clear
/// before cube is called. Only the claim owner may restore the lease after a
/// genuine release failure.
pub async fn apply_release(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    evidence: ReleaseEvidence<'_>,
    do_release: impl Future<Output = Result<()>>,
) -> LeaseReleaseOutcome {
    apply_release_choosing(db, execution, lease_id, evidence, |_| do_release).await
}

/// [`apply_release`] for callers that can release with cube's
/// `--force-reset`, which skips cube's own unpushed-work guard and salvage.
/// `release` receives whether teardown preservation succeeded and must use the
/// forced reset only when it did; after a failed preservation it must use the
/// plain release so cube keeps or salvages a dirty tree.
pub async fn apply_release_choosing<Fut: Future<Output = Result<()>>>(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    evidence: ReleaseEvidence<'_>,
    release: impl FnOnce(bool) -> Fut,
) -> LeaseReleaseOutcome {
    let current = match db.get_execution(&execution.id) {
        Ok(row) if row.cube_lease_id.as_deref() == Some(lease_id) => row,
        Ok(row) => {
            if row.cube_lease_id.is_none() {
                resolve_unreleased_attention(db, &row.id);
            }
            return LeaseReleaseOutcome::NoLease;
        }
        Err(err) => {
            return LeaseReleaseOutcome::CubeFailed {
                error: format!("{err:#}"),
            };
        }
    };
    let execution = &current;
    let ReleaseEvidence {
        cause,
        pane,
        occupancy,
        preservation,
    } = evidence;
    let (occupancy_status, occupancy_detail) = probe_occupancy(db, execution, lease_id, occupancy, pane, cause).await;
    match decide(cause, pane, occupancy_status) {
        LeaseReleaseDecision::Keep(reason) => {
            if pane == PaneStatus::Gone {
                file_occupancy_keep(db, execution, lease_id, reason, occupancy_detail.as_deref());
            }
            tracing::info!(
                execution_id = %execution.id,
                lease_id,
                reason = reason.label(),
                "workspace lease kept",
            );
            LeaseReleaseOutcome::Kept { reason }
        }
        LeaseReleaseDecision::Release => {
            // Pane and occupancy verdicts come first. Preserving snapshots the
            // working copy and may create a preserved bookmark in the shared
            // store, which must not race a worker that may still be running
            // jj in this workspace. A failure is reported and the lease is
            // returned regardless: recovery trouble never strands a workspace.
            // The failure is reported once the release outcome is known.
            let preserve_error = preservation.preserve(execution, cause).await.err();
            match db.claim_execution_workspace_release(&execution.id, lease_id) {
                Ok(true) => {}
                Ok(false) => {
                    let outcome = LeaseReleaseOutcome::NoLease;
                    report_preservation_result(db, execution, lease_id, preserve_error.as_ref(), &outcome);
                    return outcome;
                }
                Err(err) => {
                    let outcome = LeaseReleaseOutcome::CubeFailed {
                        error: format!("{err:#}"),
                    };
                    report_preservation_result(db, execution, lease_id, preserve_error.as_ref(), &outcome);
                    return outcome;
                }
            }
            let result = match release(preserve_error.is_none()).await {
                Ok(()) => {
                    tracing::info!(
                        execution_id = %execution.id,
                        lease_id,
                        cause = cause.label(),
                        "workspace lease released",
                    );
                    LeaseReleaseOutcome::Released
                }
                Err(err)
                    if err.chain().any(|source| {
                        source
                            .downcast_ref::<boss_host_execution::cube::CubeCliError>()
                            .is_some_and(|error| error.exit_code == Some(5))
                    }) =>
                {
                    LeaseReleaseOutcome::Released
                }
                Err(err) => {
                    let error = format!("{err:#}");
                    if let Err(restore_err) = db.restore_claimed_execution_workspace(
                        &execution.id,
                        lease_id,
                        execution.cube_workspace_id.as_deref(),
                        execution.workspace_path.as_deref(),
                    ) {
                        tracing::error!(
                            execution_id = %execution.id,
                            lease_id,
                            error = %format!("{restore_err:#}"),
                            "failed to restore lease columns after cube release failure",
                        );
                    }
                    raise_attention(
                        db,
                        execution,
                        LEASE_RELEASE_FAILED_ATTENTION_KIND,
                        "Workspace lease held: cube release failed",
                        &format!(
                            "The cube workspace lease `{lease_id}` was not released: {error}. \
                             Every release gate had passed, so the lease stays recorded and the \
                             leftover-lease sweep retries it; cube's TTL remains the backstop."
                        ),
                    );
                    tracing::error!(
                        execution_id = %execution.id,
                        lease_id,
                        error = %error,
                        "workspace lease release failed; keeping the lease",
                    );
                    LeaseReleaseOutcome::CubeFailed { error }
                }
            };
            report_preservation_result(db, execution, lease_id, preserve_error.as_ref(), &result);
            if result == LeaseReleaseOutcome::Released {
                if let Err(err) = db.finish_execution_workspace_release(execution) {
                    tracing::error!(error = %err, "failed to clear released workspace metadata");
                }
                resolve_unreleased_attention(db, &execution.id);
            }
            result
        }
    }
}

/// The refused lease has not been positioned by this execution. Registry-only
/// release preserves all of the occupant's files and recovery pointers.
pub async fn release_refused_workspace(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    adapter: &dyn boss_execution_contracts::HostAdapter,
) -> LeaseReleaseOutcome {
    apply_release(
        db,
        execution,
        lease_id,
        ReleaseEvidence {
            cause: TerminalCause::ProvenNeverStarted,
            pane: PaneStatus::Gone,
            occupancy: &EmptyOccupancy,
            preservation: &NoPreservation,
        },
        adapter.force_release_lease(lease_id, Some("refused occupied workspace; preserve checkout")),
    )
    .await
}

/// Preserves nothing: for a workspace this execution never positioned.
pub struct NoPreservation;

#[async_trait::async_trait]
impl Preservation for NoPreservation {
    async fn preserve(&self, _: &WorkExecution, _: TerminalCause) -> Result<()> {
        Ok(())
    }
}

/// Preserve on the owning host before clearing an absent lease record.
/// The registry-aware preservation source never snapshots a new holder's work.
/// A live working copy is snapshotted only after occupancy agrees the
/// workspace is empty. Failing to run preservation (jj, unreachable host,
/// missing recovery record or path) keeps the recovery record so a successor
/// cannot skip it. Completing preservation with an inspection files the item
/// and still reconciles, matching the held-lease path.
pub async fn reconcile_absent_lease(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    adapter: Option<&dyn HostAdapter>,
    cube: Option<&dyn CubeClient>,
    occupancy: Option<&dyn WorkspaceOccupancy>,
    workspaces: Option<&[CubeWorkspaceStatus]>,
) -> Result<LeaseReleaseOutcome> {
    let current = db.get_execution(&execution.id)?;
    if current.cube_lease_id.as_deref() != Some(lease_id) {
        return Ok(LeaseReleaseOutcome::NoLease);
    }
    let (tip_source, _) = match workspaces {
        Some(rows) => workspace_tip_source_from_listing(
            &current,
            db.workspace_lease_boundary(&current.id)?,
            db.workspace_lease_generation(&current.id)?,
            rows,
        ),
        None => {
            workspace_tip_source(
                &current,
                db.workspace_lease_boundary(&current.id)?,
                db.workspace_lease_generation(&current.id)?,
                cube,
                adapter,
            )
            .await?
        }
    };
    if matches!(tip_source, WorkspaceTipSource::Live) {
        let (occupancy_status, occupancy_detail) = match occupancy {
            Some(probe) => {
                probe_occupancy(db, &current, lease_id, probe, PaneStatus::Gone, TerminalCause::Inferred).await
            }
            None => (Occupancy::Unknown, None),
        };
        if let LeaseReleaseDecision::Keep(reason) = decide(TerminalCause::Inferred, PaneStatus::Gone, occupancy_status)
        {
            file_occupancy_keep(db, &current, lease_id, reason, occupancy_detail.as_deref());
            tracing::info!(
                execution_id = %current.id,
                lease_id,
                reason = reason.label(),
                "workspace lease kept",
            );
            return Ok(LeaseReleaseOutcome::Kept { reason });
        }
    }
    if let Err(err) = DbPreservation::new(db, adapter)
        .preserve_workspace(&current, TerminalCause::Inferred, cube, workspaces)
        .await
    {
        let reason = format!(
            "Could not preserve workspace {} before reconciling absent lease {lease_id}: {err:#}",
            current.workspace_path.as_deref().unwrap_or("(unknown path)")
        );
        db.refresh_teardown_preservation_attention(&current.id, Some(&reason), "recovery held; lease already absent")?;
        refresh_attention(
            db,
            &current,
            LEASE_UNRELEASED_ATTENTION_KIND,
            boss_engine_storage_values::attention_kinds::LEASE_PRESERVATION_FAILED_TITLE,
            &reason,
        );
        return Ok(LeaseReleaseOutcome::CubeFailed { error: reason });
    }
    db.refresh_teardown_preservation_attention(&current.id, None, "absent lease preserved")?;
    if !db.claim_execution_workspace_release(&execution.id, lease_id)? {
        return Ok(LeaseReleaseOutcome::NoLease);
    }
    db.finish_execution_workspace_release(execution)?;
    resolve_unreleased_attention(db, &execution.id);
    Ok(LeaseReleaseOutcome::Released)
}

/// Pre-start helper: the worker never started, so occupancy is not scanned.
pub async fn release_lease_after_proven_never_started(
    work_db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    adapter: &dyn boss_execution_contracts::HostAdapter,
) -> LeaseReleaseOutcome {
    let current = match work_db.get_execution(&execution.id) {
        Ok(row) if row.cube_lease_id.as_deref() == Some(lease_id) => row,
        Ok(_) => return LeaseReleaseOutcome::NoLease,
        Err(err) => {
            return LeaseReleaseOutcome::CubeFailed {
                error: format!("{err:#}"),
            };
        }
    };
    let execution = &current;
    // A previous attempt's lease may have expired or completed release after
    // a timeout. Registry absence requires no destructive workspace operation.
    if let Ok(workspaces) = adapter.list_workspaces().await
        && !workspaces.iter().any(|ws| ws.lease_id.as_deref() == Some(lease_id))
    {
        return reconcile_absent_lease(
            work_db,
            execution,
            lease_id,
            Some(adapter),
            None,
            Some(&EmptyOccupancy),
            Some(&workspaces),
        )
        .await
        .unwrap_or_else(|err| LeaseReleaseOutcome::CubeFailed {
            error: format!("{err:#}"),
        });
    }
    apply_release(
        work_db,
        execution,
        lease_id,
        ReleaseEvidence {
            cause: TerminalCause::ProvenNeverStarted,
            pane: PaneStatus::Gone,
            occupancy: &EmptyOccupancy,
            preservation: &DbPreservation::new(work_db, Some(adapter)),
        },
        adapter.release_workspace(lease_id),
    )
    .await
}

fn raise_inspect_attention(
    db: &WorkDb,
    execution: &WorkExecution,
    inspect: boss_engine_recovery::execution_bookmark::PreserveInspect,
) {
    if let Err(err) = db.raise_preserved_work_inspect_attention(&execution.id, &inspect) {
        tracing::error!(
            execution_id = %execution.id,
            error = %format!("{err:#}"),
            "could not update preserved-work inspection attention",
        );
    }
}

fn report_preservation_result(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    error: Option<&anyhow::Error>,
    outcome: &LeaseReleaseOutcome,
) {
    if let Some(err) = error {
        report_preservation_failure(db, execution, lease_id, err, outcome);
    } else if let Err(err) = db.refresh_teardown_preservation_attention(&execution.id, None, &format!("{outcome:?}")) {
        tracing::error!(execution_id = %execution.id, %err, "could not refresh teardown preservation attention");
    }
}

/// Teardown could not preserve the workspace's edits. This is the one durable
/// pointer to the unbookmarked work, worded from what the release actually did.
fn report_preservation_failure(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    err: &anyhow::Error,
    outcome: &LeaseReleaseOutcome,
) {
    tracing::warn!(
        execution_id = %execution.id,
        lease_id,
        error = %format!("{err:#}"),
        "teardown could not preserve the workspace",
    );
    let what_happened = match outcome {
        LeaseReleaseOutcome::Released => {
            format!("lease `{lease_id}` was released without a forced reset; the workspace tree was not reset")
        }
        LeaseReleaseOutcome::CubeFailed { .. } => format!(
            "lease `{lease_id}` is still held because release could not complete, and the leftover-lease sweep retries it"
        ),
        _ => format!("lease `{lease_id}` is no longer held for this run"),
    };
    let reason = format!(
        "Teardown could not preserve this run's workspace edits ({err:#}); {what_happened}. The worker's last \
             working-copy commit is not bookmarked as `preserved/{id}`; locate it in the shared jj store (for \
             example with `jj op log`)",
        id = execution.id
    );
    if let Err(err) = db.refresh_teardown_preservation_attention(&execution.id, Some(&reason), &what_happened) {
        tracing::error!(execution_id = %execution.id, %err, "could not report teardown preservation failure");
    }
}

async fn probe_occupancy(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    occupancy: &dyn WorkspaceOccupancy,
    pane: PaneStatus,
    cause: TerminalCause,
) -> (Occupancy, Option<String>) {
    let local = matches!(db.execution_host_id(&execution.id), Ok(None))
        || matches!(db.execution_host_id(&execution.id), Ok(Some(host)) if host == "local");
    if pane == PaneStatus::Present || cause == TerminalCause::ProvenNeverStarted {
        return (Occupancy::Empty, None); // Neither case may start cleanup; decide still gates on the pane.
    }
    if !local && !occupancy.probes_owning_host() {
        return (Occupancy::Unknown, None);
    }
    if local && let Some(cleanup) = occupancy.cleanup(db, execution) {
        return match bound_unowned_occupants(db, execution, cleanup.await) {
            Ok(status) => (status, None),
            Err(err) => {
                tracing::error!(execution_id = %execution.id, lease_id, error = %err, "workspace process cleanup failed");
                (Occupancy::Unknown, Some(format!("{err:#}")))
            }
        };
    }
    (
        execution
            .workspace_path
            .as_deref()
            .map_or(Occupancy::Unknown, |path| occupancy.occupancy(Path::new(path))),
        None,
    )
}

fn file_occupancy_keep(
    db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    reason: KeepReason,
    occupancy_detail: Option<&str>,
) {
    raise_attention(
        db,
        execution,
        LEASE_OCCUPANCY_KEPT_ATTENTION_KIND,
        "Workspace is waiting for remaining processes to exit",
        "The worker has exited. The engine will check the workspace again and return its lease automatically once it is empty.",
    );
    let (title, body) = occupancy_keep_attention(lease_id, reason, occupancy_detail);
    if occupancy_detail.is_some() {
        refresh_attention(db, execution, LEASE_UNRELEASED_ATTENTION_KIND, title, &body);
    } else {
        raise_attention(db, execution, LEASE_UNRELEASED_ATTENTION_KIND, title, &body);
    }
}

fn occupancy_keep_attention(
    lease_id: &str,
    reason: KeepReason,
    cleanup_detail: Option<&str>,
) -> (&'static str, String) {
    match cleanup_detail {
        Some(detail) => (
            boss_engine_storage_values::attention_kinds::LEASE_PROCESS_CLEANUP_TITLE,
            format!(
                "Lease {lease_id} remains held: {}. {detail}. Inspect the named processes on the owning host, then retry recovery. The workspace remains protected.",
                reason.label()
            ),
        ),
        None => (
            boss_engine_storage_values::attention_kinds::LEASE_RELEASE_UNCONFIRMED_TITLE,
            format!(
                "Lease {lease_id} remains held: {}. Inspect the owning host's worker process cleanup log for PIDs and retry recovery after resolving the occupants or host connectivity.",
                reason.label()
            ),
        ),
    }
}

/// Durable evidence that a remote worker's lease is being kept, so a recovery
/// successor fails with a reason once its bounded wait ends instead of holding
/// forever. Lowered by the release path when the lease returns.
pub fn keep_remote_lease(db: &WorkDb, execution: &WorkExecution, host_id: Option<&str>, reason: &str) {
    raise_attention(
        db,
        execution,
        LEASE_UNRELEASED_ATTENTION_KIND,
        "Remote worker could not be confirmed gone",
        &format!(
            "Host {}: {reason}. The workspace lease stays held. Restore connectivity or inspect the worker on that host, then retry recovery.",
            host_id.unwrap_or("(unrecorded)")
        ),
    );
}
pub fn raise_attention(db: &WorkDb, execution: &WorkExecution, kind: &str, title: &str, body: &str) {
    match db.list_attention_items(&execution.id) {
        Ok(items) if items.iter().any(|item| item.kind == kind && item.status == "open") => {
            return;
        }
        Ok(_) => {}
        Err(err) => {
            tracing::error!(
                execution_id = %execution.id,
                error = %format!("{err:#}"),
                "could not inspect workspace-lease attention",
            );
            return;
        }
    }
    if let Err(err) = db.create_attention_item(CreateAttentionItemInput {
        execution_id: Some(execution.id.clone()),
        work_item_id: None,
        kind: kind.to_owned(),
        status: None,
        title: title.to_owned(),
        body_markdown: body.to_owned(),
        resolved_at: None,
    }) {
        tracing::error!(
            execution_id = %execution.id,
            error = %format!("{err:#}"),
            "could not file workspace-lease attention",
        );
    }
}

/// Refresh an open occupancy-keep item with the latest scan. `created_at`
/// stays put so a successor's hold bound is not reset; the body is what
/// later failure messages quote.
pub fn refresh_attention(db: &WorkDb, execution: &WorkExecution, kind: &str, title: &str, body: &str) {
    if let Err(err) = db.upsert_execution_attention(&execution.id, kind, title, body) {
        tracing::error!(
            execution_id = %execution.id,
            error = %format!("{err:#}"),
            "could not refresh workspace-lease attention",
        );
    }
}

/// The lease these items describe is gone, so they no longer say anything true.
pub fn resolve_unreleased_attention(db: &WorkDb, execution_id: &str) {
    for kind in [
        LEASE_UNRELEASED_ATTENTION_KIND,
        LEASE_RELEASE_FAILED_ATTENTION_KIND,
        LEASE_OCCUPANCY_KEPT_ATTENTION_KIND,
        LEASE_RECOVERY_UNAVAILABLE_ATTENTION_KIND,
    ] {
        if let Err(err) = db.resolve_attention_kind_for_execution(execution_id, kind) {
            tracing::warn!(
                execution_id,
                kind,
                error = %format!("{err:#}"),
                "could not resolve workspace-lease attention",
            );
        }
    }
}

/// How long after a run ended unowned occupants may keep its lease. Owned
/// processes are TERM/KILLed within one cleanup pass (grace 5 s; detached-shell
/// cleanup has been measured at a 316 ms peak) and the sweep retries every
/// minute, so a process that survives ten sweeps is not a registration race: it
/// has no owner that will ever claim it.
pub const UNOWNED_OCCUPANT_BOUND_SECS: i64 = 10 * 60;

/// The run ended at least `secs` ago. A row with no end time is never settled.
pub fn settled_for(execution: &WorkExecution, secs: i64) -> bool {
    execution.finished_epoch().is_some_and(|finished| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .is_ok_and(|now| i64::try_from(now.as_secs()).is_ok_and(|now| now - finished >= secs))
    })
}

/// What an owning host's process cleanup left in a workspace, in plain data so
/// the local scan and the remote report classify through one function.
pub struct OccupantReport<'a> {
    pub occupants: &'a [u32],
    pub owners: &'a std::collections::BTreeMap<String, Vec<u32>>,
    /// Owned processes that survived TERM/KILL.
    pub remaining: &'a [u32],
    /// Processes whose identity could not be read.
    pub unknown: &'a [u32],
}

/// True when `owner` is a non-terminal execution, or a terminal one for which
/// `terminal_owner_alive` still finds the process that carried its identity.
/// An owner that resolves to no execution is not live.
pub async fn owner_still_live<F, Fut>(db: &WorkDb, owner: &str, terminal_owner_alive: &F) -> Result<bool>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    let Ok(old) = db.get_execution(owner) else {
        return Ok(false);
    };
    if !old.status.is_terminal() {
        return Ok(true);
    }
    terminal_owner_alive(owner.to_owned()).await
}

/// Classify a cleanup report into the occupancy verdict, identically for local
/// and remote workspaces. Empty proves the workspace empty. Occupants that all
/// belong to owners no live run claims are
/// [`boss_execution_contracts::UnownedOccupants`] (the bounded release applies);
/// occupants of a live run are [`boss_execution_contracts::WorkspaceOccupied`];
/// surviving owned or unreadable processes are a plain error that keeps the
/// lease. `terminal_owner_alive` decides whether a terminal owner's recorded
/// shell is still running; a host that cannot see it answers `false`.
pub async fn classify_occupants<F, Fut>(
    db: &WorkDb,
    report: OccupantReport<'_>,
    terminal_owner_alive: F,
) -> Result<Occupancy>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<bool>>,
{
    let mut live_owners = std::collections::BTreeMap::new();
    let mut stale_owners = Vec::new();
    for (owner, pids) in report.owners {
        if owner_still_live(db, owner, &terminal_owner_alive).await? {
            live_owners.insert(owner.clone(), pids.clone());
        } else {
            stale_owners.push(owner.clone());
        }
    }
    anyhow::ensure!(
        report.remaining.is_empty() && report.unknown.is_empty(),
        "workspace occupants {:?} (owners {:?}); surviving owned processes {:?}; unreadable processes {:?}",
        report.occupants,
        live_owners,
        report.remaining,
        report.unknown
    );
    if !live_owners.is_empty() {
        return Err(boss_execution_contracts::WorkspaceOccupied {
            occupants: report.occupants.to_vec(),
            owners: live_owners.into_keys().collect(),
        }
        .into());
    }
    if report.occupants.is_empty() {
        return Ok(Occupancy::Empty);
    }
    Err(anyhow::Error::from(boss_execution_contracts::UnownedOccupants {
        occupants: report.occupants.to_vec(),
    })
    .context(format!("unowned run ids {stale_owners:?}")))
}

/// Apply the bounded release for unowned occupants to an owning host's cleanup
/// report. `result` is what the host adapter returned: when it failed only
/// because unowned processes remain (see [`boss_execution_contracts::UnownedOccupants`])
/// and the run ended more than [`UNOWNED_OCCUPANT_BOUND_SECS`] ago, the lease
/// is returned loudly instead of pinned forever. Any other error, and any
/// owned or unreadable occupant, passes through unchanged and keeps the lease.
pub fn bound_unowned_occupants(db: &WorkDb, execution: &WorkExecution, result: Result<Occupancy>) -> Result<Occupancy> {
    let Err(err) = result else { return result };
    let Some(unowned) = err
        .downcast_ref::<boss_execution_contracts::UnownedOccupants>()
        .cloned()
        .or_else(|| boss_execution_contracts::UnownedOccupants::from_message(&format!("{err:#}")))
    else {
        return Err(err);
    };
    if !settled_for(execution, UNOWNED_OCCUPANT_BOUND_SECS) {
        return Err(err);
    }
    let workspace = execution.workspace_path.as_deref().unwrap_or("(unrecorded)");
    tracing::error!(
        execution_id = %execution.id,
        occupants = ?unowned.occupants,
        "releasing remote workspace lease with unowned processes still in it"
    );
    raise_attention(
        db,
        execution,
        boss_engine_storage_values::attention_kinds::UNOWNED_OCCUPANTS_RELEASED_ATTENTION_KIND,
        "Workspace lease released with unowned processes inside",
        &format!(
            "Processes {:?} were still running in {workspace} more than {UNOWNED_OCCUPANT_BOUND_SECS} seconds after this run ended. No live run claims them, so the engine did not signal them, and the lease was returned rather than held indefinitely. Inspect them on the owning host and stop them if they are stale. {err:#}",
            unowned.occupants
        ),
    );
    Ok(Occupancy::Empty)
}

/// Stop owned remote processes and report failures consistently across release paths.
pub async fn remote_cleanup_occupancy(
    work_db: &WorkDb,
    execution: &WorkExecution,
    lease_id: &str,
    host: &dyn HostAdapter,
) -> Occupancy {
    match execution.workspace_path.as_deref() {
        Some(path) => bound_unowned_occupants(
            work_db,
            execution,
            host.cleanup_execution_processes(&execution.id, std::path::Path::new(path))
                .await,
        )
        .unwrap_or_else(|err| {
                refresh_attention(work_db, execution, LEASE_UNRELEASED_ATTENTION_KIND,
                    boss_engine_storage_values::attention_kinds::LEASE_REMOTE_PROCESS_CLEANUP_TITLE, &format!("Lease {lease_id} on {}: {err:#}. Inspect the named processes or restore host connectivity, then retry recovery.", host.host_id()));
                tracing::debug!(
                    execution_id = %execution.id,
                    host_id = host.host_id(),
                    error = %format!("{err:#}"),
                    "remote lease release: workspace occupancy probe failed; keeping the lease",
                );
                Occupancy::Unknown
            }),
        _ => Occupancy::Unknown,
    }
}

/// Release a remote worker's lease through the claimed release policy, for
/// every path that releases on the strength of a recorded pid or a finished
/// turn rather than a confirmed stop. The owning host first stops the
/// execution's owned processes (`cleanup_execution_processes`), then its
/// workspace occupancy (probed through `host`) must confirm; an inconclusive
/// probe keeps the lease. Teardown
/// preservation runs on that host first and never holds the lease. `release`
/// performs the cube call for the lease id it is handed. Returns what
/// actually happened.
pub async fn release_remote_lease<Fut: std::future::Future<Output = anyhow::Result<()>>>(
    work_db: &WorkDb,
    host: &dyn boss_execution_contracts::HostAdapter,
    execution_id: &str,
    pane: PaneStatus,
    release: impl FnOnce(String) -> Fut,
) -> LeaseReleaseOutcome {
    // Re-read: the row may have settled or lost its lease since the caller looked.
    let Ok(execution) = work_db.get_execution(execution_id) else {
        return LeaseReleaseOutcome::NoLease;
    };
    let Some(lease_id) = execution.cube_lease_id.clone() else {
        return LeaseReleaseOutcome::NoLease;
    };
    let occupancy = if pane == PaneStatus::Gone {
        remote_cleanup_occupancy(work_db, &execution, &lease_id, host).await
    } else {
        Occupancy::Unknown
    };
    apply_release(
        work_db,
        &execution,
        &lease_id,
        ReleaseEvidence {
            cause: TerminalCause::Inferred,
            pane,
            occupancy: &OwningHostOccupancy(occupancy),
            preservation: &DbPreservation::new(work_db, Some(host)),
        },
        release(lease_id.clone()),
    )
    .await
}
