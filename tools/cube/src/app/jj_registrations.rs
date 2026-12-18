//! Keeping the shared store's jj workspace registrations in step with cube's
//! workspace registry.
//!
//! A registration keeps its working-copy commit visible in every view of the
//! store, so one that outlives its cube workspace is never garbage-collected.
//! Paths that drop a registry row call [`retire_registration`], and the pool GC
//! pass calls [`reconcile_jj_registrations`] to catch whatever they miss.
//! Unpublished commits are always salvaged before `jj workspace forget`.
//!
//! Both are turned off by `[pool] reconcile-jj-workspaces = false` (or
//! `CUBE_POOL_RECONCILE_JJ_WORKSPACES=0`).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::command_runner::{CommandRunner, RealCommandRunner};
use crate::metadata::{RepoRecord, WorkspaceRecord, WorkspaceState};
use crate::store::{Store, WorkspaceListFilter};
use crate::{audit, config};

use crate::app::errors::{CubeError, Result};
use crate::app::jj::run_jj_within;
use crate::app::salvage::{SalvageSource, salvage_unpublished};
use crate::app::util::{current_epoch_s, repo_lock_path};
use crate::lock::RepoLock;

/// The canonical source checkout's own workspace.
const PRIMARY_WORKSPACE: &str = "default";

fn enabled() -> bool {
    config::load_config().unwrap_or_default().pool.reconcile_jj_workspaces()
}

/// The shared store a repo's workspaces attach to, when it is materialised.
fn shared_store(repo: &RepoRecord) -> Option<&Path> {
    repo.source.as_deref().filter(|source| source.join(".jj").is_dir())
}

fn jj(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    store_path: &Path,
    args: &[&str],
    deadline: Option<Instant>,
) -> Result<String> {
    let mut full = vec!["--ignore-working-copy"];
    full.extend_from_slice(args);
    run_jj_within(
        runner,
        database_path,
        &RealCommandRunner::invocation(store_path, "jj", &full),
        deadline,
    )
}

/// Salvage whatever `record`'s registration holds that no remote has, then
/// forget it. An incomplete salvage keeps the registration.
fn salvage_and_forget(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    store_path: &Path,
    main_branch: &str,
    record: &WorkspaceRecord,
    deadline: Option<Instant>,
) -> Result<()> {
    let salvaged_to = salvage_unpublished(
        runner,
        database_path,
        record,
        &SalvageSource::registration(store_path, &record.workspace_id),
        main_branch,
        current_epoch_s()?,
        deadline,
    )?;
    if let Err(error) = jj(
        runner,
        database_path,
        store_path,
        &["workspace", "forget", &record.workspace_id],
        deadline,
    ) {
        if let Some(path) = &salvaged_to {
            crate::app::salvage::discard_salvage_record(path);
        }
        return Err(error);
    }
    audit!(
        database_path,
        "workspace.jj_registration_forgotten",
        repo = record.repo,
        workspace_id = record.workspace_id,
        salvaged_to = salvaged_to.map(|path| path.display().to_string()),
    );
    Ok(())
}

fn report_failure(database_path: Option<&Path>, repo: &str, workspace_id: &str, error: &CubeError) {
    eprintln!("cube: warning: keeping jj workspace registration `{repo}/{workspace_id}`: {error}");
    audit!(
        database_path,
        "workspace.jj_registration_kept",
        repo = repo,
        workspace_id = workspace_id,
        error = error.to_string(),
    );
}

/// Retire the registration of a workspace cube is dropping from its registry.
///
/// The caller must hold the repo lock so the id cannot be provisioned again
/// between the salvage probe and forget. Never fails the caller: whatever is
/// left behind is picked up by [`reconcile_jj_registrations`].
pub(super) fn retire_registration(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    record: &WorkspaceRecord,
) {
    retire_registration_within(runner, store, database_path, record, retirement_deadline());
}

pub(super) fn retirement_deadline() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// Cached `jj --ignore-working-copy workspace list` for a retirement sweep over
/// one repo's shared store, so a sweep of N workspaces lists the store once and
/// treats already-absent registrations as clean no-ops.
pub(super) struct RetirementSweep {
    deadline: Instant,
    registered: Option<std::result::Result<HashSet<String>, String>>,
}

impl RetirementSweep {
    pub(super) fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            registered: None,
        }
    }

    pub(super) fn retire(
        &mut self,
        runner: &dyn CommandRunner,
        store: &Store,
        database_path: Option<&Path>,
        record: &WorkspaceRecord,
    ) -> bool {
        if !enabled() {
            return true;
        }
        let repo = match store.get_repo(&record.repo) {
            Ok(Some(repo)) => repo,
            Ok(None) => return true,
            Err(error) => {
                report_failure(database_path, &record.repo, &record.workspace_id, &error);
                return false;
            }
        };
        let Some(store_path) = shared_store(&repo) else {
            return true;
        };
        if self.registered.is_none() {
            match jj(
                runner,
                database_path,
                store_path,
                &["workspace", "list"],
                Some(self.deadline),
            ) {
                Ok(listing) => {
                    let names = workspace_names(&listing).collect();
                    self.registered = Some(Ok(names));
                }
                Err(error) => {
                    report_failure(database_path, &record.repo, &record.workspace_id, &error);
                    self.registered = Some(Err(error.to_string()));
                    return false;
                }
            }
        }
        let registered = match self.registered.as_mut().expect("populated above") {
            Ok(set) => set,
            Err(message) => {
                report_failure(
                    database_path,
                    &record.repo,
                    &record.workspace_id,
                    &CubeError::InvalidArgument(message.clone()),
                );
                return false;
            }
        };
        if !registered.contains(&record.workspace_id) {
            return true;
        }
        match salvage_and_forget(
            runner,
            database_path,
            store_path,
            &repo.main_branch,
            record,
            Some(self.deadline),
        ) {
            Ok(()) => {
                registered.remove(&record.workspace_id);
                true
            }
            Err(error) => {
                report_failure(database_path, &record.repo, &record.workspace_id, &error);
                false
            }
        }
    }
}

/// Retire under the repo lock, sharing a deadline across a sweep.
pub(super) fn retire_registration_within(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    record: &WorkspaceRecord,
    deadline: Instant,
) -> bool {
    RetirementSweep::new(deadline).retire(runner, store, database_path, record)
}

/// A stand-in record for a registration that has no registry row.
pub(super) fn unregistered_record(repo: &str, workspace_id: &str, workspace_path: PathBuf) -> WorkspaceRecord {
    WorkspaceRecord {
        repo: repo.to_string(),
        workspace_id: workspace_id.to_string(),
        workspace_path,
        state: WorkspaceState::Free,
        lease_id: None,
        holder: None,
        task: None,
        leased_at_epoch_s: None,
        lease_expires_at_epoch_s: None,
        head_commit: None,
        last_release_reason: None,
        health_status: None,
        unhealthy_since_epoch_s: None,
        last_holder: None,
        last_task: None,
        last_activity_at_epoch_s: None,
        lease_generation: Default::default(),
        probe_failures: 0,
        probe_backoff_until_epoch_s: None,
    }
}

/// Parse one `jj workspace list` line (`<name>: <commit summary>`).
/// jj 0.46+ quotes names containing spaces or revset metacharacters with
/// double-quote escaping (e.g. `"my:ws name": ...`).
fn parse_workspace_list_line(line: &str) -> Option<String> {
    if line.starts_with('"') {
        let mut escaped = false;
        for (idx, ch) in line.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => {
                    if line[idx + 1..].starts_with(": ") {
                        return serde_json::from_str::<String>(&line[..=idx]).ok();
                    }
                    break;
                }
                _ => {}
            }
        }
    }
    line.split_once(": ").map(|(name, _)| name.to_string())
}

/// Names `jj workspace list` reports, one `<name>: <commit summary>` per line.
fn workspace_names(listing: &str) -> impl Iterator<Item = String> + '_ {
    listing.lines().filter_map(parse_workspace_list_line)
}

/// Reserve all store-side names, including registrations kept after failed salvage.
pub(super) fn registered_workspace_ids(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    repo: &RepoRecord,
) -> Result<Vec<String>> {
    if !enabled() {
        return Ok(vec![]);
    }
    let Some(path) = shared_store(repo) else {
        return Ok(vec![]);
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    match jj(runner, database_path, path, &["workspace", "list"], Some(deadline)) {
        Ok(listing) => Ok(workspace_names(&listing).collect()),
        Err(error) => {
            eprintln!(
                "cube: warning: could not list jj workspace registrations for `{}` before minting: {error}",
                repo.repo
            );
            Ok(vec![])
        }
    }
}

/// Every workspace id cube has a row for, in any repo and any state.
fn known_workspace_ids(store: &Store) -> Result<HashSet<String>> {
    Ok(store
        .list_workspaces_filtered(&WorkspaceListFilter::default())?
        .into_iter()
        .map(|record| record.workspace_id)
        .collect())
}

/// Forget every registration that no cube workspace accounts for. Returns how
/// many were forgotten.
///
/// Skipped: ids with a registry row, the source checkout's own workspace,
/// quarantined or half-removed directories (kept reachable for recovery), and
/// names whose pool directory exists but has not been discovered yet.
pub(super) fn reconcile_jj_registrations(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    deadline: Option<Instant>,
) -> usize {
    if !enabled() {
        return 0;
    }
    let repos = match store.list_repos() {
        Ok(repos) => repos,
        Err(error) => {
            eprintln!("cube: warning: jj registration reconcile cannot list repos: {error}");
            return 0;
        }
    };
    // Repos can share one store; each store is reconciled once.
    let mut stores: BTreeMap<&Path, Vec<&RepoRecord>> = BTreeMap::new();
    for repo in &repos {
        if let Some(store_path) = shared_store(repo) {
            stores.entry(store_path).or_default().push(repo);
        }
    }

    let mut forgotten = 0;
    for (store_path, repos) in stores {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        match reconcile_store(runner, store, database_path, store_path, &repos, deadline) {
            Ok(count) => forgotten += count,
            Err(error) => eprintln!(
                "cube: warning: jj registration reconcile of {} failed: {error}",
                store_path.display()
            ),
        }
    }
    forgotten
}

fn reconcile_store(
    runner: &dyn CommandRunner,
    store: &Store,
    database_path: Option<&Path>,
    store_path: &Path,
    repos: &[&RepoRecord],
    deadline: Option<Instant>,
) -> Result<usize> {
    let listing = jj(runner, database_path, store_path, &["workspace", "list"], deadline)?;
    let known = known_workspace_ids(store)?;
    let unknown: Vec<String> = workspace_names(&listing)
        .filter(|name| name != PRIMARY_WORKSPACE && !known.contains(name))
        .collect();
    if unknown.is_empty() {
        return Ok(0);
    }
    // The source checkout need not be named `default`.
    let primary = jj(
        runner,
        database_path,
        store_path,
        &["log", "--no-graph", "-r", "@", "-T", "working_copies"],
        deadline,
    )?;
    let primary: HashSet<&str> = primary
        .split_whitespace()
        .filter_map(|name| name.strip_suffix('@'))
        .collect();

    // A repo whose prefix matches names the pool the registration came from.
    let owner = |name: &str| {
        repos
            .iter()
            .find(|repo| name.starts_with(&repo.workspace_prefix))
            .unwrap_or(&repos[0])
    };
    let mut forgotten = 0;
    for name in &unknown {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            break;
        }
        if primary.contains(name.as_str()) {
            continue;
        }
        let repo = owner(name);
        // Provisioning holds this lock from `jj workspace add` until the row is
        // written. Never wait for it: a lease is more urgent than this pass.
        let mut locks = Vec::with_capacity(repos.len());
        for repo in repos {
            match RepoLock::try_acquire(&repo_lock_path(&repo.repo, database_path)?)? {
                Some(lock) => locks.push(lock),
                None => return Ok(forgotten),
            }
        }
        if known_workspace_ids(store)?.contains(name) {
            continue;
        }
        let mut held_back = false;
        for repo in repos {
            held_back |= repo.workspace_root.join(name).exists()
                || super::registration::quarantined_workspace_ids(repo)?
                    .iter()
                    .any(|id| id == name);
        }
        if held_back {
            continue;
        }
        let record = unregistered_record(&repo.repo, name, repo.workspace_root.join(name));
        match salvage_and_forget(runner, database_path, store_path, &repo.main_branch, &record, deadline) {
            Ok(()) => forgotten += 1,
            Err(error) => report_failure(database_path, &record.repo, name, &error),
        }
    }
    Ok(forgotten)
}
