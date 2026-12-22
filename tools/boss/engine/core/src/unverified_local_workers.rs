//! Startup decision for local executions whose worker cannot be verified.
//!
//! A local run row is written before its tmux identity is persisted, so an
//! engine restart inside that window leaves an execution recorded as running
//! with no pane to find. Each such execution is judged on its own evidence:
//!
//! - a recorded pid that is still alive (or a pid read or liveness probe that
//!   is indeterminate) means a worker may well be running, so the execution is
//!   placed in [`UnverifiedWorkerReport::protected_execution_ids`]: startup
//!   gives it an `Unknown` verdict, no reaper treats it as dead, and it
//!   remains adoptable;
//! - a run whose last durable write predates kernel boot, has no valid
//!   recorded pid, or has a dead pid (`ESRCH`) means the spawn never completed
//!   (or belonged to a prior boot), so the execution alone is terminalized
//!   with [`boss_work_db::INTERRUPTED_SPAWN_REASON`] and normal retry and
//!   progression take over.
//!
//! Nothing here gates dispatch of any other execution, and nothing is ever
//! signalled: a process that cannot be attributed is left alone.

use std::collections::HashSet;

use anyhow::Result;

use crate::dead_pid_sweep::{PidStatus, probe_pid};
use crate::work::WorkDb;

/// Margin subtracted from kernel boot time before treating a run's last
/// durable write as predating boot, absorbing NTP/clock skew across reboots.
const PRE_BOOT_MARGIN_SECS: i64 = 3_600;

/// Outcome of [`classify_unverified_local_workers`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct UnverifiedWorkerReport {
    /// Executions with a live recorded process or an indeterminate liveness
    /// check. Startup must not treat these as dead on the strength of a cube
    /// lease alone.
    pub protected_execution_ids: Vec<String>,
    /// Executions whose spawn was interrupted: no live process and no pane.
    pub interrupted_execution_ids: Vec<String>,
}

impl UnverifiedWorkerReport {
    /// Exclude executions that boot-time tmux adoption already proved live
    /// (adopted directly or handed off for terminal convergence). Live pane
    /// evidence always overrides an earlier or partial durable-identity state.
    pub fn exclude_live_executions(&mut self, live_execution_ids: &HashSet<String>) {
        self.protected_execution_ids
            .retain(|id| !live_execution_ids.contains(id));
        self.interrupted_execution_ids
            .retain(|id| !live_execution_ids.contains(id));
    }

    /// Overlay this classification onto the startup cube-probe report.
    pub fn apply_to_probe_report(&self, probe_report: &mut crate::run_reconcile::RunReconcileReport) {
        for id in &self.protected_execution_ids {
            probe_report
                .verdicts
                .insert(id.clone(), crate::run_reconcile::RunReconcileVerdict::Unknown);
        }
        for id in &self.interrupted_execution_ids {
            probe_report
                .verdicts
                .insert(id.clone(), crate::run_reconcile::RunReconcileVerdict::Dead);
        }
    }

    /// Orphan an interrupted spawn and own its first preservation/release.
    /// The startup classification (after tmux adoption) supplies pane-death
    /// evidence that the ordinary no-pid lease sweep cannot establish. Kept
    /// releases record that evidence so the sweep can retry occupancy/cube.
    /// Other executions follow the cube probe's ordinary reap path.
    pub async fn reap(
        &self,
        work_db: &WorkDb,
        execution_id: &str,
        verdict: &crate::run_reconcile::RunReconcileVerdict,
        cube: &dyn boss_execution_contracts::CubeClient,
        occupancy: Option<&dyn crate::workspace_lease_release::WorkspaceOccupancy>,
    ) -> Result<Option<crate::work::WorkExecution>> {
        if self.interrupted_execution_ids.iter().any(|id| id == execution_id) {
            let current = work_db.get_execution(execution_id)?;
            let execution = if current.status == boss_protocol::ExecutionStatus::Orphaned
                && current.last_error.as_deref() == Some(boss_work_db::INTERRUPTED_SPAWN_REASON)
            {
                // An earlier engine may have stopped after the terminal write.
                current
            } else {
                work_db.reap_interrupted_local_spawn(execution_id)?
            };
            if let Some(lease_id) = execution.cube_lease_id.as_deref() {
                let outcome = release_interrupted_spawn(work_db, &execution, lease_id, cube, occupancy).await;
                tracing::info!(execution_id, ?outcome, "startup interrupted-spawn workspace recovery");
            }
            return Ok(Some(execution));
        }
        work_db.reap_startup_dead_execution(execution_id, verdict)
    }
}

async fn release_interrupted_spawn(
    work_db: &WorkDb,
    execution: &crate::work::WorkExecution,
    lease_id: &str,
    cube: &dyn boss_execution_contracts::CubeClient,
    occupancy: Option<&dyn crate::workspace_lease_release::WorkspaceOccupancy>,
) -> crate::workspace_lease_release::LeaseReleaseOutcome {
    use crate::workspace_lease_release::{
        HostOccupancy, LeaseReleaseOutcome, PaneStatus, reconcile_absent_lease, release_lease_after_inferred_death_with,
    };
    let occupancy = occupancy.unwrap_or(&HostOccupancy);
    // A manual cube release does not clear the engine's lease columns or
    // record a preserved tip. Reconcile that stale record without releasing
    // the workspace again (it might now belong to another execution).
    if let Ok(rows) = cube.list_workspaces().await
        && !rows.iter().any(|row| row.lease_id.as_deref() == Some(lease_id))
    {
        return reconcile_absent_lease(
            work_db,
            execution,
            lease_id,
            None,
            Some(cube),
            Some(occupancy),
            Some(&rows),
        )
        .await
        .unwrap_or_else(|error| LeaseReleaseOutcome::CubeFailed {
            error: format!("{error:#}"),
        });
    }
    release_lease_after_inferred_death_with(
        work_db,
        execution,
        PaneStatus::Gone,
        None,
        Some(occupancy),
        Some(cube),
        cube.release_workspace(lease_id),
    )
    .await
}

/// Epoch seconds at which the running kernel booted, or `None` when the
/// platform cannot say. `None` is never treated as evidence.
pub(crate) fn kernel_boot_epoch_secs() -> Option<i64> {
    kernel_boot_epoch_secs_impl()
}

#[cfg(target_os = "macos")]
fn kernel_boot_epoch_secs_impl() -> Option<i64> {
    let mut boottime = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut len = std::mem::size_of::<libc::timeval>();
    let name = c"kern.boottime";
    // SAFETY: `boottime` is a valid, writable timeval of exactly `len` bytes,
    // and sysctl writes at most `len` bytes into it.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&mut boottime as *mut libc::timeval).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len != std::mem::size_of::<libc::timeval>() || boottime.tv_sec <= 0 {
        return None;
    }
    Some(boottime.tv_sec)
}

#[cfg(target_os = "linux")]
fn kernel_boot_epoch_secs_impl() -> Option<i64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    stat.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|secs| *secs > 0)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn kernel_boot_epoch_secs_impl() -> Option<i64> {
    None
}

/// Whether a run whose last durable write was at `last_write_epoch` is proven
/// dead by a kernel that booted at `boot_epoch`.
fn run_predates_boot(last_write_epoch: Option<i64>, boot_epoch: Option<i64>) -> bool {
    match (last_write_epoch, boot_epoch) {
        (Some(last_write), Some(boot)) => last_write.saturating_add(PRE_BOOT_MARGIN_SECS) < boot,
        _ => false,
    }
}

/// Sort local startup candidates that have no recorded tmux identity into
/// protected (live pid or indeterminate probe) or interrupted (pre-boot, no
/// recorded pid, or dead pid).
pub fn classify_unverified_local_workers(work_db: &WorkDb) -> Result<UnverifiedWorkerReport> {
    let boot_epoch = kernel_boot_epoch_secs();
    if boot_epoch.is_none() {
        tracing::warn!("startup: kernel boot time is unavailable; pre-boot runs cannot be proven dead this startup");
    }
    classify_unverified_local_workers_with(
        work_db,
        |id| work_db.latest_local_run_last_write_epoch(id),
        |id| work_db.latest_local_shell_pid_for_execution(id),
        probe_pid,
        boot_epoch,
    )
}

fn classify_unverified_local_workers_with(
    work_db: &WorkDb,
    read_last_write_epoch: impl Fn(&str) -> Result<Option<i64>>,
    read_shell_pid: impl Fn(&str) -> Result<Option<i64>>,
    probe: impl Fn(i32) -> PidStatus,
    boot_epoch_secs: Option<i64>,
) -> Result<UnverifiedWorkerReport> {
    let mut report = UnverifiedWorkerReport::default();
    for (execution_id, work_item_id) in work_db.local_workers_without_tmux_identity()? {
        let last_write = match read_last_write_epoch(&execution_id) {
            Ok(last_write) => last_write,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    error = %format!("{err:#}"),
                    "startup: failed to read last write time for unverified local worker; treating boot evidence as unknown",
                );
                None
            }
        };
        if run_predates_boot(last_write, boot_epoch_secs) {
            tracing::warn!(
                execution_id,
                work_item_id,
                last_write_epoch = ?last_write,
                boot_epoch_secs = ?boot_epoch_secs,
                "startup: local worker has no tmux identity and predates kernel boot; treating its spawn as interrupted",
            );
            report.interrupted_execution_ids.push(execution_id);
            continue;
        }

        let recorded_pid = match read_shell_pid(&execution_id) {
            Ok(pid) => pid,
            Err(err) => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    error = %format!("{err:#}"),
                    "startup: failed to read shell pid for unverified local worker; keeping execution protected",
                );
                report.protected_execution_ids.push(execution_id);
                continue;
            }
        };

        let Some(pid) = recorded_pid
            .filter(|pid| *pid > 0)
            .and_then(|pid| i32::try_from(pid).ok())
        else {
            tracing::warn!(
                execution_id,
                work_item_id,
                recorded_pid = ?recorded_pid,
                "startup: local worker has no tmux identity and no recorded pid; treating its spawn as interrupted",
            );
            report.interrupted_execution_ids.push(execution_id);
            continue;
        };

        match probe(pid) {
            PidStatus::Alive | PidStatus::PermissionDenied => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    shell_pid = pid,
                    "startup: local worker has no tmux identity but its process is alive; leaving it adoptable",
                );
                report.protected_execution_ids.push(execution_id);
            }
            PidStatus::Dead => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    shell_pid = pid,
                    "startup: local worker has no tmux identity and its recorded process is gone; treating its spawn as interrupted",
                );
                report.interrupted_execution_ids.push(execution_id);
            }
            PidStatus::Unknown(err) => {
                tracing::warn!(
                    execution_id,
                    work_item_id,
                    shell_pid = pid,
                    error = %err,
                    "startup: liveness probe for unverified local worker was indeterminate; keeping execution protected",
                );
                report.protected_execution_ids.push(execution_id);
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use boss_work_db::WorkDbTestCreators;
    use boss_work_db::{CreateChoreInput, CreateProductInput, RequestExecutionInput};

    fn running_execution(db: &WorkDb, name: &str, pid: Option<i64>) -> String {
        let product = db
            .create_product(
                CreateProductInput::builder()
                    .name(format!("product-{name}"))
                    .repo_remote_url("https://example.invalid/repo.git")
                    .build(),
            )
            .unwrap();
        let chore = db
            .create_chore(CreateChoreInput::builder().product_id(product.id).name(name).build())
            .unwrap();
        let execution = db
            .request_execution(RequestExecutionInput::builder().work_item_id(chore.id).build())
            .unwrap();
        db.start_execution_run(
            &execution.id,
            "worker-1",
            "repo",
            "lease",
            "workspace",
            "/tmp/workspace",
        )
        .unwrap();
        if let Some(pid) = pid {
            db.set_run_shell_pid_for_execution(&execution.id, pid).unwrap();
        }
        execution.id
    }

    #[test]
    fn live_pid_is_protected_and_missing_or_dead_pid_is_interrupted() {
        let (_dir, db) = crate::test_support::open_db();
        let live = running_execution(&db, "live", Some(i64::from(std::process::id())));
        let unknown = running_execution(&db, "unknown", None);
        let dead = running_execution(&db, "dead", Some(i64::from(i32::MAX)));

        let mut report = classify_unverified_local_workers(&db).unwrap();
        report.interrupted_execution_ids.sort();

        let mut expected = vec![unknown, dead];
        expected.sort();
        assert_eq!(report.protected_execution_ids, vec![live]);
        assert_eq!(report.interrupted_execution_ids, expected);
    }

    #[test]
    fn executions_with_a_tmux_identity_are_not_considered() {
        let (_dir, db) = crate::test_support::open_db();
        let identified = running_execution(&db, "identified", None);
        assert!(
            db.record_tmux_spawn_intent_for_execution(&identified, "boss", "boss-worker-1", "tok-identified")
                .unwrap()
        );
        assert_eq!(
            classify_unverified_local_workers(&db).unwrap(),
            UnverifiedWorkerReport::default()
        );
    }

    #[test]
    fn an_interrupted_orphan_with_a_surviving_pid_is_still_protected() {
        let (_dir, db) = crate::test_support::open_db();
        let live = running_execution(&db, "orphan-live", Some(i64::from(std::process::id())));
        db.reap_interrupted_local_spawn(&live).unwrap();
        let report = classify_unverified_local_workers(&db).unwrap();
        assert_eq!(report.protected_execution_ids, [live]);
        assert!(report.interrupted_execution_ids.is_empty());
    }

    #[test]
    fn indeterminate_pid_read_or_probe_error_keeps_execution_protected() {
        let (_dir, db) = crate::test_support::open_db();
        let read_err = running_execution(&db, "read-err", Some(42));
        let probe_err = running_execution(&db, "probe-err", Some(43));

        let mut report = classify_unverified_local_workers_with(
            &db,
            |_| Ok(None),
            |id| {
                if id == read_err {
                    Err(anyhow::anyhow!("sqlite busy"))
                } else {
                    db.latest_local_shell_pid_for_execution(id)
                }
            },
            |_| PidStatus::Unknown(std::io::Error::from(std::io::ErrorKind::Other)),
            None,
        )
        .unwrap();
        report.protected_execution_ids.sort();

        let mut expected = vec![read_err, probe_err];
        expected.sort();
        assert_eq!(report.protected_execution_ids, expected);
        assert!(report.interrupted_execution_ids.is_empty());
    }

    #[test]
    fn pre_boot_run_with_live_pid_is_interrupted_while_post_boot_stays_protected() {
        let (_dir, db) = crate::test_support::open_db();
        let exec = running_execution(&db, "pre-boot", Some(i64::from(std::process::id())));
        let now = boss_engine_utils::epoch_time::now_epoch_secs();

        // Kernel booted more than PRE_BOOT_MARGIN_SECS after the run's last
        // durable write: a live pid can only be OS pid reuse, so treat as
        // interrupted.
        let report = classify_unverified_local_workers_with(
            &db,
            |id| db.latest_local_run_last_write_epoch(id),
            |id| db.latest_local_shell_pid_for_execution(id),
            probe_pid,
            Some(now + PRE_BOOT_MARGIN_SECS + 60),
        )
        .unwrap();
        assert!(report.protected_execution_ids.is_empty());
        assert_eq!(report.interrupted_execution_ids, vec![exec.clone()]);

        // Inside the pre-boot margin or with no boot timestamp, the live pid
        // stays protected.
        for boot in [None, Some(now + PRE_BOOT_MARGIN_SECS / 2), Some(now - 1)] {
            let report = classify_unverified_local_workers_with(
                &db,
                |id| db.latest_local_run_last_write_epoch(id),
                |id| db.latest_local_shell_pid_for_execution(id),
                probe_pid,
                boot,
            )
            .unwrap();
            assert_eq!(report.protected_execution_ids, vec![exec.clone()], "boot={boot:?}");
            assert!(report.interrupted_execution_ids.is_empty(), "boot={boot:?}");
        }
    }

    #[test]
    fn exclude_live_executions_removes_adopted_ids_from_interrupted_and_protected() {
        let mut report = UnverifiedWorkerReport {
            protected_execution_ids: vec!["exec-prot".to_owned(), "exec-adopted-prot".to_owned()],
            interrupted_execution_ids: vec!["exec-int".to_owned(), "exec-adopted-int".to_owned()],
        };
        let live = HashSet::from(["exec-adopted-prot".to_owned(), "exec-adopted-int".to_owned()]);
        report.exclude_live_executions(&live);
        assert_eq!(report.protected_execution_ids, vec!["exec-prot".to_owned()]);
        assert_eq!(report.interrupted_execution_ids, vec!["exec-int".to_owned()]);
    }

    #[test]
    fn reaping_an_interrupted_spawn_terminalizes_only_that_execution() {
        let (_dir, db) = crate::test_support::open_db();
        let interrupted = running_execution(&db, "interrupted", None);
        let other = running_execution(&db, "other", Some(i64::from(std::process::id())));

        let reaped = db.reap_interrupted_local_spawn(&interrupted).unwrap();

        assert_eq!(reaped.status, boss_work_db::ExecutionStatus::Orphaned);
        assert_eq!(
            reaped.last_error.as_deref(),
            Some(boss_work_db::INTERRUPTED_SPAWN_REASON)
        );
        assert_eq!(
            db.get_execution(&other).unwrap().status,
            boss_work_db::ExecutionStatus::Running
        );
    }
}
