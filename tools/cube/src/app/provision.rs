//! Minting a brand-new workspace when the pool has nothing free, and running
//! its `.cube/setup.yaml` steps.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use workspace_procs::WorkspaceProcessTable;

use crate::command_runner::{CommandInvocation, CommandRunner, JjGate};
use crate::metadata::{RepoRecord, WorkspaceRecord};
use crate::setup::{SetupReport, run_setup_engine};
use crate::store::Store;
use crate::{audit, setup};

use crate::app::disk::DiskSpace;
use crate::app::errors::{CubeError, Result};
use crate::app::jj::{
    is_retryable_backend_lock_error, jj_update_stale_recovery_kind, network_cmd_timeout, workspace_path_exists,
};
use crate::app::jj_registrations::registered_workspace_ids;
use crate::app::process_guard::{audit_sweep, ensure_no_live_processes};
use crate::app::reclaim::assert_mint_headroom;
use crate::app::util::{current_epoch_s, repo_lock_path};
use crate::lock::RepoLock;

/// Extra `jj workspace add` attempts after a git-backend lock. The
/// working copy can exist before the keep-ref write, so each retry forgets
/// the partial attach first.
const WORKSPACE_ADD_LOCK_RETRIES: u32 = 3;
const WORKSPACE_ADD_LOCK_RETRY_WAIT: Duration = Duration::from_millis(50);

fn forget_staging_workspace(
    runner: &dyn CommandRunner,
    canonical: &Path,
    repo_record: &RepoRecord,
    workspace_id: &str,
    staging_path: &Path,
) -> Result<()> {
    if !staging_path.exists() {
        return Ok(());
    }
    // Best-effort: tolerate "no such workspace" when there is nothing to forget.
    let _ = runner.run(&CommandInvocation {
        cwd: repo_record.workspace_root.clone(),
        program: "jj".to_string(),
        args: vec![
            "--ignore-working-copy".to_string(),
            "-R".to_string(),
            canonical.display().to_string(),
            "workspace".to_string(),
            "forget".to_string(),
            workspace_id.to_string(),
        ],
        env: vec![],
    });
    fs::remove_dir_all(staging_path).map_err(|source| CubeError::WorkspaceDirRemove {
        path: staging_path.to_path_buf(),
        source,
    })?;
    Ok(())
}

pub(super) fn next_workspace_id(prefix: &str, existing: &[String]) -> String {
    let mut max_n: u32 = 0;
    let mut found_any = false;
    for id in existing {
        if let Some(suffix) = id.strip_prefix(prefix)
            && let Ok(n) = suffix.parse::<u32>()
        {
            found_any = true;
            if n > max_n {
                max_n = n;
            }
        }
    }
    let next = if found_any { max_n + 1 } else { 1 };
    format!("{prefix}{next:03}")
}

/// Grow the pool by one workspace.
///
/// There is deliberately no cap on how many times this may succeed. The pool
/// is an optimisation — reuse a known-good checkout — and a lease for a
/// reachable repo always succeeds; bounding disk is the job of the reclamation
/// passes in [`crate::app::reclaim`], not of admission control here.
///
/// The one thing that can stop a mint is the *volume* being below cube's
/// free-space floor after reclamation has already tried and failed to clear
/// it — see [`assert_mint_headroom`]. That is a fact about the host, not about
/// the pool: it fires identically whether the repo has three workspaces or
/// three hundred, and it leaves reusing an existing free workspace working.
pub(super) fn auto_create_workspace(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    repo_record: &RepoRecord,
    existing: &[crate::metadata::WorkspaceCandidate],
    shared_gate: &mut Option<JjGate>,
) -> Result<crate::metadata::WorkspaceCandidate> {
    let mut existing_ids: Vec<String> = existing.iter().map(|c| c.workspace_id.clone()).collect();
    existing_ids.extend(super::registration::quarantined_workspace_ids(repo_record)?);
    existing_ids.extend(registered_workspace_ids(runner, database_path, repo_record)?);
    let workspace_id = next_workspace_id(&repo_record.workspace_prefix, &existing_ids);
    let workspace_path = repo_record.workspace_root.join(&workspace_id);

    fs::create_dir_all(&repo_record.workspace_root).map_err(|e| CubeError::WorkspaceDirCreate {
        path: repo_record.workspace_root.clone(),
        source: e,
    })?;

    // After create_dir_all, so the probe has a path on the volume to stat even
    // on a first-ever provision, and before the attach, so a refusal costs
    // nothing and leaves no partial state.
    assert_mint_headroom(&repo_record.repo, &repo_record.workspace_root)?;

    // The canonical repo is the single shared object store every pool workspace
    // attaches to via `jj workspace add` — the cube design (R4) chose the
    // shared-store/worktree model and explicitly REJECTED "fresh clone per
    // task". `cube repo ensure` materialises it at `repo_record.source`: a
    // colocated jj repo whose `origin` is the real GitHub upstream and which
    // carries a local `main` bookmark. Without it there is nothing to attach to,
    // so surface a clear, actionable error instead of silently regressing to an
    // independent clone.
    let canonical = repo_record.source.as_ref().ok_or_else(|| {
        CubeError::InvalidArgument(format!(
            "cannot grow the workspace pool for repo `{}`: it has no canonical source repo to \
             attach to. Run `cube repo ensure` first so cube materialises the shared object store \
             (default `~/.local/share/cube/repos/{}`); pool workspaces are `jj workspace add` \
             attachments to it, not independent clones.",
            repo_record.repo, repo_record.repo
        ))
    })?;
    if !canonical.join(".jj").is_dir() {
        return Err(CubeError::InvalidArgument(format!(
            "canonical source repo for `{}` at `{}` has no `.jj/` store — it was never \
             materialised or has been removed. Run `cube repo ensure` to (re)create the shared \
             store before leasing.",
            repo_record.repo,
            canonical.display()
        )));
    }

    // Attach under a dotted staging name first, then publish it under its final
    // name with an atomic rename. A create interrupted mid-flight leaves only the
    // dotted staging dir — which `discover_workspaces` ignores (it doesn't match
    // the workspace prefix) — so a partially-populated tree can never be observed
    // as a pool entry and become a "broken-empty" husk (issue #845 part 2a). The
    // rename is safe across `jj workspace add`: jj resolves a workspace from the
    // `.jj/` it finds relative to cwd, not from any path recorded in the store, so
    // moving the directory after the attach is transparent. The repo lock is held
    // across the whole lease, so the staging name can't race a concurrent create.
    let staging_path = repo_record.workspace_root.join(format!(".incoming-{workspace_id}"));

    // `jj workspace add` attaches a new working copy that SHARES the canonical
    // store: the new `.jj/repo` is a file POINTER to `<canonical>/.jj/repo`, not a
    // full history copy (the whole point — see incident: independent clones were
    // tens of GB each). `--name <workspace_id>` pins the store-side workspace name
    // to the pool id regardless of the staging basename, so the publish rename
    // needs no fix-up. This is a local operation; the timeout is only a backstop.
    //
    // A leftover staging dir (prior create interrupted after the store
    // registration, or a lock retry after jj created the working copy then
    // failed on a keep-ref) must be forgotten before re-adding, or jj
    // collides with "workspace already exists".
    let add = CommandInvocation {
        cwd: repo_record.workspace_root.clone(),
        program: "jj".to_string(),
        args: vec![
            "-R".to_string(),
            canonical.display().to_string(),
            "workspace".to_string(),
            "add".to_string(),
            "--name".to_string(),
            workspace_id.clone(),
            staging_path.display().to_string(),
        ],
        env: vec![],
    };
    let mut attempt: u32 = 0;
    let mut recovered_stale = false;
    loop {
        forget_staging_workspace(runner, canonical, repo_record, &workspace_id, &staging_path)?;
        match runner.run_with_timeout(&add, network_cmd_timeout()) {
            Ok(_) => break,
            Err(err) if attempt < WORKSPACE_ADD_LOCK_RETRIES && is_retryable_backend_lock_error(&err) => {
                attempt += 1;
                eprintln!(
                    "cube: `jj workspace add --name {workspace_id}` hit a git lock \
                     (attempt {attempt}/{WORKSPACE_ADD_LOCK_RETRIES}); retrying: {err}"
                );
                thread::sleep(WORKSPACE_ADD_LOCK_RETRY_WAIT);
            }
            Err(err) if !recovered_stale && jj_update_stale_recovery_kind(&err).is_some() => {
                recovered_stale = true;
                eprintln!(
                    "cube: `jj workspace add --name {workspace_id}` found a stale primary; \
                     refreshing the source working copy and retrying: {err}"
                );
                // Exclusive recovery cannot run while this process still holds
                // the lease's shared gate. Drop it, refresh, then re-take shared
                // if the caller had one.
                let had_shared = shared_gate.is_some();
                *shared_gate = None;
                let recovered = crate::app::store_gc::recover_stale_primary(runner, database_path, canonical);
                if had_shared {
                    *shared_gate = Some(JjGate::shared_for_database_with_runner(database_path, runner)?);
                }
                recovered?;
            }
            Err(err) => return Err(err),
        }
    }

    // No per-workspace remote/bookmark setup is needed: the shared store already
    // carries `origin` = the real GitHub upstream and a local `main` bookmark, both
    // established once by `materialize_repo_source_if_missing` at ensure time. Every
    // attached workspace sees them, so the lease's later `jj new main` resolves.

    super::registration::stamp_workspace(repo_record, &staging_path)?;

    // Publish atomically. Staging and final live under the same workspace_root
    // (one filesystem), so the rename is atomic and the final path appears
    // only when the attach is complete.
    fs::rename(&staging_path, &workspace_path).map_err(|source| CubeError::WorkspaceDirCreate {
        path: workspace_path.clone(),
        source,
    })?;

    // Pool growth — the failure mode that produced 520 mono workspaces — left
    // no direct trace before this event existed. It had to be reconstructed
    // after the fact from `was_auto_created: true` on `lease.acquired`, which
    // only records the mints that went on to a successful lease and says
    // nothing about how large the pool was when each one happened. Record the
    // mint itself, with the pool size and the disk it landed on, so the growth
    // curve is readable directly.
    let disk = DiskSpace::probe(&repo_record.workspace_root).ok();
    audit!(
        database_path,
        "workspace.created",
        repo = repo_record.repo,
        workspace_id = workspace_id,
        workspace_path = workspace_path.display().to_string(),
        canonical_source = canonical.display().to_string(),
        pool_size_before = existing.len(),
        pool_size_after = existing.len() + 1,
        disk_available_bytes = disk.map(|d| d.available_bytes),
        disk_total_bytes = disk.map(|d| d.total_bytes),
    );

    Ok(crate::metadata::WorkspaceCandidate {
        workspace_id,
        workspace_path,
    })
}

/// Self-heal a broken-empty pool entry: a workspace directory that exists but
/// has neither `.jj/` nor `.git/`. Such a husk holds no recoverable work
/// (no commits, no working copy), so remove the directory and forget its
/// registry row, freeing the slot for a fresh clone. Called from the lease
/// path so a degraded pool self-repairs instead of blocking a lease
/// (issue #845 part 2b).
///
/// Returns true only when the directory and row were removed.
///
/// Anything still running inside the husk is reaped first; when that cannot be verified
/// the directory is kept (a husk is never worth killing the wrong process or
/// deleting a tree something still uses) and the lease provisions a fresh
/// workspace instead of failing.
pub(super) fn gc_broken_empty_workspace(
    table: &dyn WorkspaceProcessTable,
    store: &mut Store,
    database_path: Option<&Path>,
    repo: &str,
    workspace_id: &str,
    workspace_path: &Path,
) -> Result<bool> {
    if super::fs_util::is_recursive_removal(workspace_path)? {
        let verification = ensure_no_live_processes(table, workspace_id, workspace_path);
        let removal_allowed = verification.is_ok();
        let sweep = verification.unwrap_or_else(|refusal| refusal.report);
        audit_sweep(database_path, repo, workspace_id, "remove", &sweep);
        if !removal_allowed {
            let detail = sweep.verification_error().unwrap_or_else(|| sweep.survivor_summary());
            eprintln!(
                "warning: cube workspace `{repo}/{workspace_id}` is broken-empty at {} but could not be \
                 verified free of running processes ({detail}); keeping the directory and provisioning a \
                 fresh workspace",
                workspace_path.display(),
            );
            return Ok(false);
        }
    }
    super::fs_util::remove_workspace_tree(workspace_path)?;
    store.forget_workspace(repo, workspace_id)?;
    eprintln!(
        "warning: cube workspace `{repo}/{workspace_id}` had neither .git/ nor .jj/ \
         (broken-empty) at {}; removing the husk and provisioning a fresh workspace",
        workspace_path.display(),
    );
    audit!(
        database_path,
        "workspace.broken_empty_gc",
        repo = repo,
        workspace_id = workspace_id,
        workspace_path = workspace_path.display().to_string(),
    );
    Ok(true)
}

pub(super) fn run_setup_for_workspace(
    store: &Store,
    runner: &dyn CommandRunner,
    workspace: &WorkspaceRecord,
) -> Result<SetupReport> {
    run_setup_for_lease(store, runner, workspace, true)
}

/// Run setup for a workspace. With `enforce_registration`, a workspace
/// provisioned under a previous repo registration (its registration stamp is
/// missing or differs from the source's) is refused rather than reporting an
/// empty success. Recovery leases (`--allow-dirty`) skip the check so work in
/// an older workspace stays reachable. The decision uses only the stamps, never
/// the contents of the source working copy, which need not match main.
pub(super) fn run_setup_for_lease(
    store: &Store,
    runner: &dyn CommandRunner,
    workspace: &WorkspaceRecord,
    enforce_registration: bool,
) -> Result<SetupReport> {
    if enforce_registration
        && let Some(repo) = store.get_repo(&workspace.repo)?
        && !super::registration::registration_matches(&repo, &workspace.workspace_path)?
    {
        return Err(CubeError::InvalidArgument(format!(
            "workspace {} was provisioned under a previous registration of repo `{}`, so its setup cannot be trusted; release the lease and lease again so cube replaces it (the old directory is preserved, not deleted)",
            workspace.workspace_path.display(),
            workspace.repo
        )));
    }
    let Some(config) = setup::read_setup_config(&workspace.workspace_path)? else {
        return Ok(SetupReport::empty());
    };
    let now = current_epoch_s()?;
    let report = run_setup_engine(store, runner, workspace, &config, now)?;
    emit_tolerated_failure_warnings(&report);
    Ok(report)
}

/// Write tolerated-failure warnings to stderr so they surface in `--json`
/// mode as well as the human-readable `RunResult::message` path.
fn emit_tolerated_failure_warnings(report: &SetupReport) {
    for step in report.tolerated_failures() {
        eprintln!(
            "warning: setup step `{}` failed but was tolerated (allow_failure): {}",
            step.id,
            step.warning_detail().unwrap_or(""),
        );
    }
}

pub(super) fn format_lease_message(lease_message: &str, report: &SetupReport) -> String {
    if report.steps.is_empty() {
        return lease_message.to_string();
    }
    format!("{lease_message} Setup: {}", format_setup_counts(report))
}

pub(super) fn format_setup_message(workspace_id: &str, report: &SetupReport) -> String {
    if report.steps.is_empty() {
        return format!("No setup steps are configured for {workspace_id}.");
    }
    format!("Setup complete for {workspace_id}: {}", format_setup_counts(report))
}

/// `N ran, M skipped.` plus, when any step was a tolerated failure,
/// `, K warning(s) (id, …).` and a line of that step's captured stderr.
fn format_setup_counts(report: &SetupReport) -> String {
    let mut out = format!("{} ran, {} skipped", report.ran_count(), report.skipped_count());
    let warnings: Vec<_> = report.tolerated_failures().collect();
    if !warnings.is_empty() {
        let ids = warnings
            .iter()
            .map(|step| step.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if report.warning_count() == 1 {
            "warning"
        } else {
            "warnings"
        };
        out.push_str(&format!(", {} {noun} ({ids})", report.warning_count()));
    }
    out.push('.');
    for step in warnings {
        if let Some(detail) = step.warning_detail() {
            out.push('\n');
            out.push_str(detail);
        }
    }
    out
}

pub(super) fn discover_workspaces(repo: &RepoRecord) -> Result<Vec<crate::metadata::WorkspaceCandidate>> {
    let mut candidates = Vec::new();
    if !repo.workspace_root.is_dir() {
        return Ok(candidates);
    }
    for entry in fs::read_dir(&repo.workspace_root).map_err(|e| CubeError::WorkspaceDirRead {
        path: repo.workspace_root.clone(),
        source: e,
    })? {
        let entry = entry.map_err(|e| CubeError::WorkspaceDirRead {
            path: repo.workspace_root.clone(),
            source: e,
        })?;
        let file_type = entry.file_type().map_err(|e| CubeError::WorkspaceDirRead {
            path: entry.path(),
            source: e,
        })?;
        if !file_type.is_dir() {
            continue;
        }

        let workspace_id = entry.file_name();
        let workspace_id = workspace_id.to_string_lossy().to_string();
        if !workspace_id.starts_with(&repo.workspace_prefix) {
            continue;
        }

        candidates.push(crate::metadata::WorkspaceCandidate {
            workspace_id,
            workspace_path: entry.path(),
        });
    }

    candidates.sort_by(|left, right| left.workspace_id.cmp(&right.workspace_id));
    Ok(candidates)
}

/// Sync discovered rows under the repo lock, retiring missing rows before pruning.
pub(super) fn sync_workspaces(
    runner: &dyn CommandRunner,
    store: &mut Store,
    database_path: Option<&Path>,
    repo: &str,
    candidates: &[crate::metadata::WorkspaceCandidate],
) -> Result<()> {
    super::reconcile::reconcile_missing_workspaces_in_repo(runner, store, database_path, repo, current_epoch_s()?)?;
    store.sync_workspaces(repo, candidates)
}

pub(super) fn find_workspace_record(
    runner: &dyn CommandRunner,
    store: &mut Store,
    database_path: Option<&Path>,
    workspace_path: &Path,
) -> Result<Option<crate::metadata::WorkspaceRecord>> {
    let existing = store.get_workspace_by_path(workspace_path)?;
    if let Some(record) = &existing
        && workspace_path_exists(record)
    {
        return Ok(existing);
    }
    let existing_repo = existing.as_ref().map(|record| record.repo.as_str());
    let file_name = workspace_path.file_name().map(|name| name.to_string_lossy());
    for repo in store.list_repos()? {
        let matches_prefix = workspace_path.starts_with(&repo.workspace_root)
            && file_name
                .as_deref()
                .is_some_and(|name| name.starts_with(&repo.workspace_prefix));
        let matches_existing = existing_repo == Some(repo.repo.as_str());
        if !matches_prefix && !matches_existing {
            continue;
        }
        let Some(_lock) = RepoLock::try_acquire(&repo_lock_path(&repo.repo, database_path)?)? else {
            continue;
        };
        let candidates = discover_workspaces(&repo)?;
        sync_workspaces(runner, store, database_path, &repo.repo, &candidates)?;
    }
    Ok(store
        .get_workspace_by_path(workspace_path)?
        .filter(workspace_path_exists))
}

#[cfg(test)]
mod tests {
    use super::{format_lease_message, format_setup_message};
    use crate::setup::{SetupReport, StepOutcome, StepStatus};

    fn failed_warning(id: &str, stderr: &str) -> StepOutcome {
        StepOutcome {
            id: id.to_string(),
            status: StepStatus::Failed {
                error: format!("command `sh -c cp` failed with exit code 1: {stderr}"),
                allow_failure: true,
                stderr: Some(stderr.to_string()),
            },
            fingerprint: "abc".to_string(),
            duration_ms: 1,
        }
    }

    fn ran(id: &str) -> StepOutcome {
        StepOutcome {
            id: id.to_string(),
            status: StepStatus::Ran,
            fingerprint: "def".to_string(),
            duration_ms: 1,
        }
    }

    #[test]
    fn format_lease_message_includes_warning_count_id_and_stderr() {
        let report = SetupReport {
            steps: vec![
                failed_warning("copy-config", "cp: /tmp/base/config.toml: No such file or directory"),
                ran("after"),
            ],
        };
        let message = format_lease_message("Leased mono-agent-001 at /tmp/ws.", &report);
        assert!(
            message.contains("Setup: 1 ran, 0 skipped, 1 warning (copy-config)."),
            "summary should name the tolerated step, got: {message}"
        );
        assert!(
            message.contains("cp: /tmp/base/config.toml: No such file or directory"),
            "warning must surface the command stderr verbatim, got: {message}"
        );
    }

    #[test]
    fn format_setup_message_keeps_legacy_counts_when_no_warnings() {
        let report = SetupReport {
            steps: vec![ran("deps")],
        };
        assert_eq!(
            format_setup_message("mono-agent-001", &report),
            "Setup complete for mono-agent-001: 1 ran, 0 skipped."
        );
    }
}

#[cfg(test)]
mod broken_empty_removal_tests {
    use workspace_procs_testing::{StaticProcessTable, UnreadableTable, fake_process};

    use super::*;
    use crate::metadata::WorkspaceCandidate;

    fn seeded(tempdir: &tempfile::TempDir) -> (Store, std::path::PathBuf) {
        let mut store = Store::open_at(tempdir.path().join("cube.db")).unwrap();
        let path = fs::canonicalize(tempdir.path()).unwrap().join("mono-agent-001");
        fs::create_dir_all(path.join("leftover")).unwrap();
        store
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@example.com:org/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: tempdir.path().to_path_buf(),
                workspace_prefix: "mono-agent-".to_string(),
                source: None,
                clone_command: None,
            })
            .unwrap();
        store
            .sync_workspaces(
                "mono",
                &[WorkspaceCandidate {
                    workspace_id: "mono-agent-001".to_string(),
                    workspace_path: path.clone(),
                }],
            )
            .unwrap();
        (store, path)
    }

    #[test]
    fn husk_symlink_is_unlinked_without_sweeping_its_target() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        let target = path.with_file_name("target");
        fs::rename(&path, &target).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some(target.to_str().unwrap()))], 900);
        assert!(gc_broken_empty_workspace(&table, &mut store, None, "mono", "mono-agent-001", &path).unwrap());
        assert!(fs::symlink_metadata(&path).is_err());
        assert!(target.join("leftover").exists());
        assert!(table.signals().is_empty());
    }

    #[test]
    fn husk_with_a_killable_occupant_is_reaped_then_removed() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some(path.to_str().unwrap()))], 900);
        gc_broken_empty_workspace(&table, &mut store, None, "mono", "mono-agent-001", &path).unwrap();
        assert!(!path.exists());
        assert!(!table.is_alive(40));
        assert!(store.list_workspaces("mono").unwrap().is_empty());
    }

    #[test]
    fn husk_with_an_immortal_occupant_is_retained_and_the_lease_continues() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some(path.to_str().unwrap()))], 900);
        table.immortal(40);
        gc_broken_empty_workspace(&table, &mut store, None, "mono", "mono-agent-001", &path)
            .expect("verification failure must not fail provisioning");
        assert!(path.join("leftover").exists(), "directory is retained");
        assert!(table.is_alive(40));
        assert_eq!(store.list_workspaces("mono").unwrap().len(), 1, "row is not forgotten");
    }

    #[test]
    fn husk_is_retained_when_the_process_table_cannot_be_read() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        gc_broken_empty_workspace(&UnreadableTable, &mut store, None, "mono", "mono-agent-001", &path).unwrap();
        assert!(path.join("leftover").exists());
        assert_eq!(store.list_workspaces("mono").unwrap().len(), 1);
    }
    fn audited(tempdir: &tempfile::TempDir) -> Vec<serde_json::Value> {
        let mut events = Vec::new();
        if let Ok(read) = fs::read_dir(tempdir.path().join("audit")) {
            for entry in read.flatten() {
                for line in fs::read_to_string(entry.path()).unwrap().lines() {
                    events.push(serde_json::from_str::<serde_json::Value>(line).unwrap());
                }
            }
        }
        events
            .into_iter()
            .filter(|e| e["event"] == "workspace.processes_reaped")
            .collect()
    }

    #[test]
    fn husk_reap_is_audited_with_the_remove_phase_and_the_killed_pid() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        let database = tempdir.path().join("cube.db");
        let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some(path.to_str().unwrap()))], 900);
        gc_broken_empty_workspace(&table, &mut store, Some(&database), "mono", "mono-agent-001", &path).unwrap();
        let events = audited(&tempdir);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["phase"], "remove");
        assert_eq!(events[0]["refused"], false);
        assert_eq!(events[0]["workspace_id"], "mono-agent-001");
        assert_eq!(events[0]["processes"]["killed"][0]["pid"], 40);
    }

    #[test]
    fn refused_husk_still_audits_its_partial_sweep() {
        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        let database = tempdir.path().join("cube.db");
        let table = StaticProcessTable::new(vec![fake_process(40, 1, "tool", Some(path.to_str().unwrap()))], 900);
        table.immortal(40);
        gc_broken_empty_workspace(&table, &mut store, Some(&database), "mono", "mono-agent-001", &path).unwrap();
        let events = audited(&tempdir);
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["phase"], "remove");
        assert_eq!(events[0]["processes"]["killed"][0]["pid"], 40);
        assert_eq!(events[0]["refused"], true);
        assert_eq!(events[0]["processes"]["survivors"][0]["pid"], 40);

        let tempdir = tempfile::tempdir().unwrap();
        let (mut store, path) = seeded(&tempdir);
        let database = tempdir.path().join("cube.db");
        gc_broken_empty_workspace(
            &UnreadableTable,
            &mut store,
            Some(&database),
            "mono",
            "mono-agent-001",
            &path,
        )
        .unwrap();
        let events = audited(&tempdir);
        assert_eq!(events[0]["refused"], true);
        assert_eq!(events[0]["processes"]["error"], "process list unavailable");
    }
}
