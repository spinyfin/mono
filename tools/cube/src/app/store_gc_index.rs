//! Index-cache cleanup wiring. The index lock excludes only other collectors
//! and interrupted-run recovery; it never excludes ordinary jj or leases.
use std::path::Path;
use std::time::Duration;

use cube_index_gc::{LOCK, QUARANTINE, Report};
use workspace_procs::WorkspaceProcessTable;

use crate::app::errors::{CubeError, Result};
use crate::app::store_gc::wait_for_jj_quiescence;
use crate::app::store_gc_quiet::{StoreQuiet, switch_on};
use crate::command_runner::CommandRunner;
use crate::lock::{RepoLock, shared_repo_dir};

/// Default on; disabling stops new removals but never disables crash recovery.
pub(crate) const INDEX_GC_ENV: &str = "CUBE_STORE_GC_INDEX";

/// Called before cube runs jj, including the first workspace-add on a lease.
/// The normal empty case is a single existence probe after resolving the store.
/// An active collector owns its quarantine and is left alone.
pub(crate) fn recover_before_jj(cwd: &Path) -> Result<()> {
    let repo = match shared_repo_dir(cwd) {
        Ok(repo) => repo,
        Err(_) if !cwd.ancestors().any(|dir| dir.join(".jj").exists()) => return Ok(()),
        Err(error) => return Err(error),
    };
    if !repo.join(QUARANTINE).try_exists().map_err(CubeError::Io)? {
        return Ok(());
    }
    let Some(_lock) = RepoLock::try_acquire(&repo.join(LOCK))? else {
        return Ok(());
    };
    let report = cube_index_gc::recover(&repo);
    if report.unreadable != 0 {
        return Err(CubeError::InvalidArgument(format!(
            "could not restore interrupted index cleanup: {}",
            report.errors.join("; ")
        )));
    }
    Ok(())
}

pub(super) fn collect(
    runner: &dyn CommandRunner,
    source: &Path,
    processes: Option<&dyn WorkspaceProcessTable>,
) -> Report {
    let run = || -> Result<Report> {
        let repo = shared_repo_dir(source)?;
        let Some(_lock) = RepoLock::try_acquire(&repo.join(LOCK))? else {
            return Ok(Report {
                deferred: true,
                ..Report::default()
            });
        };
        let enabled = switch_on(std::env::var(INDEX_GC_ENV).ok().as_deref());
        Ok(cube_index_gc::collect(&repo, enabled, || match processes {
            Some(processes) => StoreQuiet::new(processes, source).is_ok_and(|probe| probe.is_quiet()),
            None => wait_for_jj_quiescence(runner, source, Duration::ZERO, Duration::ZERO).unwrap_or(false),
        }))
    };
    run().unwrap_or_else(|error| Report {
        unreadable: 1,
        errors: vec![error.to_string()],
        ..Report::default()
    })
}
