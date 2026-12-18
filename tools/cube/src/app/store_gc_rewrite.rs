//! Prepare expensive operation rewrites without excluding readers.
use super::*;
use std::fs;

#[path = "store_gc_private.rs"]
mod private_store;

use crate::app::rewrite_scratch::{PREFIX as SCRATCH_PREFIX, PRODUCED_HEADS as PRODUCED_FILE};

/// Refresh a primary left stale by a legacy in-place collection.
///
/// Callers must not hold the maintenance gate shared: this takes exclusivity
/// the same way staged GC does, so `workspace update-stale` cannot merge a
/// racing operation head.
pub(crate) fn recover_stale_primary(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    source: &Path,
) -> Result<()> {
    let gate = jj_maintenance_gate(database_path, MAINTENANCE_CMD_TIMEOUT)?.ok_or(CubeError::MaintenanceBusy)?;
    gate.recover_quarantine(runner)?;
    runner.run_with_timeout(
        &gated_jj_invocation(source, &["workspace", "update-stale"]),
        MAINTENANCE_CMD_TIMEOUT,
    )?;
    Ok(())
}

/// Repair primaries left stale by the legacy in-place collector before
/// preparing a staged rewrite. Release the reader before taking exclusivity.
/// A `converge` preparation skips building the rewritten head's commit index:
/// the published head takes over the index of the head it replaces instead
/// (see [`PreparedRewrite::publish`]). It also leaves its scratch directory
/// behind when it is dropped unpublished, for [`sweep_unpublished`].
pub(super) fn prepare_with_recovery(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    source: &Path,
    cut: &str,
    converge: bool,
) -> Result<Option<PreparedRewrite>> {
    let reader = JjGate::shared_for_database(database_path)?;
    let snapshot = snapshot_primary(runner, source, MAINTENANCE_CMD_TIMEOUT);
    if let Err(error) = snapshot {
        if crate::app::jj::jj_update_stale_recovery_kind(&error).is_none() {
            return Err(error);
        }
        drop(reader);
        recover_stale_primary(runner, database_path, source)?;
    } else {
        drop(reader);
    }
    let _reader = JjGate::shared_for_database(database_path)?;
    PreparedRewrite::prepare(runner, source, cut, converge, MAINTENANCE_CMD_TIMEOUT)
}

/// Operation heads and the operation store are private during preparation.
/// Existing immutable objects are hard-linked into the scratch; jj's new
/// objects stay there even if the child fails before producing a head.
/// Publication imports completed output only after persisting its heads.
/// A failed import retains the scratch for [`sweep_unpublished`].
#[derive(bon::Builder)]
#[builder(on(String, into))]
pub(super) struct PreparedRewrite {
    scratch: PathBuf,
    #[builder(default)]
    cut: String,
    #[builder(default)]
    original: String,
    #[builder(default)]
    rewritten: String,
    /// Every rewritten head this scratch produced, oldest first.
    #[builder(default)]
    produced: Vec<String>,
    /// Keep the scratch, and with it the record of `produced`, when this is
    /// dropped with operation files still to delete.
    leave_for_sweep: bool,
    #[builder(default)]
    published: std::cell::Cell<bool>,
    /// How long the last rewrite in this scratch took.
    #[builder(default)]
    rewrite_took: Duration,
}

impl Drop for PreparedRewrite {
    fn drop(&mut self) {
        let owes_cleanup = self.leave_for_sweep && !self.published.get() && !self.produced.is_empty();
        if !owes_cleanup {
            let _ = fs::remove_dir_all(&self.scratch);
        }
    }
}

impl PreparedRewrite {
    pub(super) fn prepare(
        runner: &dyn CommandRunner,
        source: &Path,
        cut: &str,
        converge: bool,
        timeout: Duration,
    ) -> Result<Option<Self>> {
        // Flush edits the primary working copy holds, so the head recorded
        // below already contains them. Refreshing a working copy that still
        // has unsnapshotted edits snapshots it at its pre-rewrite operation
        // and merges that history back into the rewritten one.
        snapshot_primary(runner, source, timeout)?;
        let Some(original) = single_op_head_before_rewrite(source)? else {
            return Ok(None);
        };
        let mut prepared = Self::builder()
            .scratch(
                tempfile::Builder::new()
                    .prefix(SCRATCH_PREFIX)
                    .tempdir_in(source.join(".jj"))
                    .map_err(CubeError::Io)?
                    .keep(),
            )
            .cut(cut)
            .leave_for_sweep(true)
            .build();
        let scratch = prepared.scratch.clone();
        let repo = scratch.join(".jj/repo");
        fs::create_dir_all(repo.join("op_heads/heads")).map_err(CubeError::Io)?;
        fs::copy(source.join(".jj/repo/op_heads/type"), repo.join("op_heads/type")).map_err(CubeError::Io)?;
        for entry in fs::read_dir(source.join(".jj/repo")).map_err(CubeError::Io)? {
            let entry = entry.map_err(CubeError::Io)?;
            if entry.file_name() == "op_store" {
                private_store::link_missing(&entry.path(), &repo.join("op_store"))?;
            } else if entry.file_name() != "op_heads" {
                std::os::unix::fs::symlink(entry.path(), repo.join(entry.file_name())).map_err(CubeError::Io)?;
            }
        }
        std::os::unix::fs::symlink(source.join(".jj/working_copy"), scratch.join(".jj/working_copy"))
            .map_err(CubeError::Io)?;
        prepared.rewrite_from(runner, original, timeout)?;
        if !converge {
            // Build the rewritten head's commit index before excluding readers.
            runner.run_with_timeout(
                &private_store::invocation(
                    &scratch,
                    &[
                        "--ignore-working-copy",
                        "--at-operation",
                        &prepared.rewritten,
                        "log",
                        "-r",
                        "root()",
                        "--no-graph",
                        "-T",
                        "commit_id",
                    ],
                ),
                timeout,
            )?;
        }
        Ok(Some(prepared))
    }

    /// Run the abandon in the scratch from the live head `original`. jj
    /// derives an operation's id from its content, so a second run from a
    /// later head reproduces the earlier rewrite's operations and writes only
    /// one small file for each operation recorded since.
    fn rewrite_from(&mut self, runner: &dyn CommandRunner, original: String, timeout: Duration) -> Result<()> {
        let scratch = self.scratch.as_path();
        let heads = scratch.join(".jj/repo/op_heads/heads");
        for entry in fs::read_dir(&heads).map_err(CubeError::Io)? {
            fs::remove_file(entry.map_err(CubeError::Io)?.path()).map_err(CubeError::Io)?;
        }
        fs::write(heads.join(&original), b"").map_err(CubeError::Io)?;
        // jj may allocate a new config id for this copied repo. Keep its
        // configuration inside the disposable directory too.
        let abandon = private_store::invocation(
            scratch,
            &["--ignore-working-copy", "op", "abandon", &format!("..{}", self.cut)],
        );
        let started = Instant::now();
        runner.run_with_timeout(&abandon, timeout)?;
        self.rewrite_took = started.elapsed();
        let heads = op_heads(scratch)?;
        let [rewritten] = heads.as_slice() else {
            return Err(CubeError::InvalidArgument(
                "prepared rewrite did not produce exactly one head".into(),
            ));
        };
        if *rewritten != original && !self.produced.contains(rewritten) {
            self.produced.push(rewritten.clone());
            private_store::persist_heads(scratch, &self.produced)?;
        }
        self.original = original;
        self.rewritten = rewritten.clone();
        Ok(())
    }

    /// Bring the rewrite up to the store's current head, in the same scratch.
    /// `false` when the store has no single head to rewrite from right now.
    /// The caller has already snapshotted the primary working copy.
    pub(super) fn catch_up(&mut self, runner: &dyn CommandRunner, source: &Path, timeout: Duration) -> Result<bool> {
        let Some(original) = single_op_head_before_rewrite(source)? else {
            return Ok(false);
        };
        if original != self.original {
            private_store::link_missing(
                &source.join(".jj/repo/op_store"),
                &self.scratch.join(".jj/repo/op_store"),
            )?;
            self.rewrite_from(runner, original, timeout)?;
        }
        Ok(true)
    }

    /// How long the last rewrite took: what the next catch-up will cost,
    /// since jj walks the whole log again even when little is new.
    pub(super) fn rewrite_took(&self) -> Duration {
        self.rewrite_took
    }

    /// The head the rewrite replaces.
    pub(super) fn original(&self) -> &str {
        &self.original
    }

    /// The prepared head: the trusted anchor for every later ancestry check.
    pub(super) fn rewritten(&self) -> &str {
        &self.rewritten
    }

    pub(super) fn is_current(&self, source: &Path) -> Result<bool> {
        Ok(op_heads(source)? == [self.original.clone()])
    }

    /// Give the rewritten head the commit index jj already holds for the head
    /// it replaces. The two operations have the same view, so that index
    /// answers every query at the rewritten head, and the first command after
    /// publication does not rebuild one over the whole log (minutes on a
    /// large store, for every command that starts meanwhile). Returns the
    /// association files created.
    fn adopt_index(&self, source: &Path) -> Result<Vec<PathBuf>> {
        let mut adopted = Vec::new();
        // jj 0.26 names the association `operations/<id>`, later jj
        // `op_links/<id>`; a store shared by both holds both.
        for links in ["operations", "op_links"] {
            let links = source.join(".jj/repo/index").join(links);
            let (from, to) = (links.join(&self.original), links.join(&self.rewritten));
            if !from.is_file() || to.exists() {
                continue;
            }
            let staged = links.join(format!("{}.cube-tmp", self.rewritten));
            fs::copy(&from, &staged).map_err(CubeError::Io)?;
            fs::rename(&staged, &to).map_err(CubeError::Io)?;
            adopted.push(to);
        }
        Ok(adopted)
    }

    /// Caller holds exclusivity, has observed a quiet store, checked the old
    /// head, and installed the durable quarantine marker. A crash between
    /// publishing the new head and removing the old leaves two heads and
    /// therefore fails closed in quarantine recovery. This is a
    /// compare-and-swap on the operation head: it publishes only while the
    /// head the rewrite was prepared from is still the store's only head.
    /// With `adopt_index` the rewritten head takes over that head's commit
    /// index first; otherwise the caller has built one.
    pub(super) fn publish(&self, source: &Path, adopt_index: bool) -> Result<()> {
        if !self.is_current(source)? {
            return Err(CubeError::InvalidArgument(
                "operation heads advanced after rewrite preparation; nothing published".into(),
            ));
        }
        // Persist ownership before importing any completed output. Recovery
        // can list the complete graph privately even after a partial import.
        private_store::persist_heads(&self.scratch, &self.produced)?;
        private_store::import(&self.scratch, source)?;
        let heads = source.join(".jj/repo/op_heads/heads");
        if self.original != self.rewritten {
            let adopted = if adopt_index {
                self.adopt_index(source)?
            } else {
                Vec::new()
            };
            let created = fs::File::create(heads.join(&self.rewritten)).and_then(|file| file.sync_all());
            if let Err(error) = created {
                // Nothing was published: leave no index entry for it either.
                for link in adopted {
                    let _ = fs::remove_file(link);
                }
                let _ = fs::remove_file(heads.join(&self.rewritten));
                return Err(CubeError::Io(error));
            }
            fs::File::open(&heads)
                .map_err(CubeError::Io)?
                .sync_all()
                .map_err(CubeError::Io)?;
            // From here the rewritten operations are live history.
            self.published.set(true);
            fs::remove_file(heads.join(&self.original)).map_err(CubeError::Io)?;
            fs::File::open(&heads)
                .map_err(CubeError::Io)?
                .sync_all()
                .map_err(CubeError::Io)?;
        }
        self.published.set(true);
        Ok(())
    }

    /// Delete the operation files this preparation wrote, unless one of its
    /// heads was published. Returns how many files were removed.
    /// The caller holds the maintenance gate, shared or exclusive.
    pub(super) fn discard(mut self, runner: &dyn CommandRunner, source: &Path) -> Result<usize> {
        let removed = remove_unpublished(runner, source, &self.scratch, &self.produced)?;
        self.leave_for_sweep = false;
        Ok(removed)
    }
}

/// Every operation id reachable from `head`, read without loading the repo.
fn operation_ids(runner: &dyn CommandRunner, source: &Path, head: &str) -> Result<Vec<String>> {
    let listing = runner.run_with_timeout(
        &private_store::invocation(
            source,
            &[
                "--ignore-working-copy",
                "--at-operation",
                head,
                "op",
                "log",
                "--no-graph",
                "-T",
                r#"id ++ "\n""#,
            ],
        ),
        MAINTENANCE_CMD_TIMEOUT,
    )?;
    Ok(listing
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect())
}

/// Delete the operation files reachable from the unpublished rewritten heads
/// `produced` and from no live head. Nothing is deleted when any of them is a
/// live head, or when the live history cannot be listed.
///
/// Only an explicit publication makes a rewritten operation reachable, and
/// the caller holds the per-repo upkeep lock, so an id that is unreachable
/// here cannot become reachable later. The files hold no views or commits:
/// a rewrite reuses the views of the operations it copies.
fn remove_unpublished(runner: &dyn CommandRunner, source: &Path, scratch: &Path, produced: &[String]) -> Result<usize> {
    if produced.is_empty() {
        return Ok(0);
    }
    let live_heads = op_heads(source)?;
    if live_heads.is_empty() || live_heads.iter().any(|head| produced.contains(head)) {
        return Ok(0);
    }
    let mut live = std::collections::HashSet::new();
    for head in &live_heads {
        live.extend(operation_ids(runner, source, head)?);
    }
    let mut written = std::collections::BTreeSet::new();
    // Later rewrites contain the earlier ones, so the newest usually lists
    // everything.
    for head in produced.iter().rev() {
        if !written.contains(head) {
            let listing_source = if scratch.join(".jj/repo/op_store").is_dir() {
                scratch
            } else {
                source
            };
            written.extend(operation_ids(runner, listing_source, head)?);
        }
    }
    let operations = source.join(".jj/repo/op_store/operations");
    let mut removed = 0;
    for id in written.iter().filter(|id| !live.contains(*id)) {
        match fs::remove_file(operations.join(id)) {
            Ok(()) => removed += 1,
            // The root operation has no file.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(CubeError::Io(error)),
        }
    }
    Ok(removed)
}

/// Whether a failed or killed pass left a scratch directory in this store.
pub(super) fn has_leftover_scratch(source: &Path) -> bool {
    leftover_scratches(source).is_ok_and(|leftover| !leftover.is_empty())
}

fn leftover_scratches(source: &Path) -> Result<Vec<PathBuf>> {
    let mut leftover = Vec::new();
    for entry in fs::read_dir(source.join(".jj")).map_err(CubeError::Io)? {
        let entry = entry.map_err(CubeError::Io)?;
        if entry.file_name().to_string_lossy().starts_with(SCRATCH_PREFIX) {
            leftover.push(entry.path());
        }
    }
    Ok(leftover)
}

/// Clear what a failed or killed pass left behind: its scratch directories,
/// and the operation files of the rewrites it had finished but not published.
/// Returns how many operation files were removed. The caller holds the
/// per-repo upkeep lock, so no scratch directory here is in use, and the
/// maintenance gate, shared or exclusive.
///
/// Failed cleanup retains the complete private graph and its record so that
/// another pass can retry without needing a successful collection.
pub(super) fn sweep_unpublished(runner: &dyn CommandRunner, source: &Path) -> Result<usize> {
    let mut removed = 0;
    for scratch in leftover_scratches(source)? {
        let record = match fs::read_to_string(scratch.join(PRODUCED_FILE)) {
            Ok(record) => record,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                eprintln!(
                    "cube: store gc: retaining {}: cannot read ownership: {error}",
                    scratch.display()
                );
                continue;
            }
        };
        let produced: Vec<String> = record
            .lines()
            .map(str::trim)
            .filter(|head| !head.is_empty())
            .map(str::to_owned)
            .collect();
        match remove_unpublished(runner, source, &scratch, &produced) {
            Ok(count) => removed += count,
            Err(error) => {
                eprintln!(
                    "cube: store gc: retaining {} for cleanup retry: {error}",
                    scratch.display()
                );
                continue;
            }
        }
        fs::remove_dir_all(&scratch).map_err(CubeError::Io)?;
    }
    Ok(removed)
}

/// Snapshot the store's primary working copy now. A no-op when it holds no
/// edits; otherwise it records one operation, which a prepared rewrite sees as
/// progress. Any jj command snapshots first, so `status` is portable across
/// the supported versions.
pub(super) fn snapshot_primary(runner: &dyn CommandRunner, source: &Path, timeout: Duration) -> Result<()> {
    runner
        .run_with_timeout(&gated_jj_invocation(source, &["status"]), timeout)
        .map(drop)
}

/// The store's only operation head. `workspace update-stale` cannot be pinned
/// to an operation, and jj merges multiple heads on load, so a refresh is
/// never run over several.
fn single_head(source: &Path, rewritten: &str, when: &str) -> Result<String> {
    let heads = op_heads(source)?;
    let [head] = heads.as_slice() else {
        return Err(CubeError::InvalidArgument(format!(
            "the store at {} holds {} operation heads {when} (expected only {rewritten}); not refreshing the \
             working copy, which would merge them",
            source.display(),
            heads.len()
        )));
    };
    Ok(head.clone())
}

/// Require exactly one operation head, and that it is `rewritten` or safely
/// descends from it. The head set is verified both before and after
/// `workspace update-stale` rather than trusted. Every caller holds the
/// maintenance gate exclusively, so the ancestry walk runs as a holder.
fn require_head_on(source: &Path, runner: &dyn CommandRunner, rewritten: &str, when: &str) -> Result<()> {
    let head = single_head(source, rewritten, when)?;
    if head != rewritten {
        crate::app::store_gc_integrity::require_safe_progress_gate_held(runner, source, rewritten, &head)?;
    }
    Ok(())
}

/// Refresh the primary working copy onto the published rewrite and verify the
/// result. Used right after publication, with the gate held exclusively.
pub(super) fn complete_refresh(
    runner: &dyn CommandRunner,
    source: &Path,
    rewritten: &str,
    timeout: Duration,
) -> Result<()> {
    require_head_on(source, runner, rewritten, "before the working-copy refresh")?;
    runner.run_with_timeout(&gated_jj_invocation(source, &["workspace", "update-stale"]), timeout)?;
    require_head_on(source, runner, rewritten, "after the working-copy refresh")
}

/// Refresh the working copy of every free, healthy workspace of `repo` onto
/// the published rewrite, and return how many were refreshed and how many
/// could not be.
///
/// The rewrite gives every kept operation a new id, so each working copy's
/// recorded operation is no longer an ancestor of the head. jj newer than
/// 0.26 then refuses every command in that workspace as "a sibling of the
/// working copy's operation", and only after walking both the rewritten log
/// and the one it replaced to find that out; `workspace update-stale` walks
/// them again. On a log of tens of thousands of operations each walk costs
/// seconds, which is more than a lease allows one candidate, so a lease that
/// met such a workspace passed it over and provisioned a cold one, every
/// time, until collection had deleted the old log. Paying for the walk here,
/// once per workspace and off the lease path, leaves the pool reusable.
///
/// Only workspaces a lease would itself probe and refresh are touched: free,
/// and not recorded dirty, conflicted or quarantined. A leased workspace
/// belongs to its holder, and one holding unsnapshotted edits would have them
/// snapshotted at its pre-rewrite operation, merging that history back in.
/// The caller holds the maintenance gate shared, so leases proceed meanwhile;
/// a lease that reaches a workspace first refreshes it itself, and jj's
/// working-copy lock serialises the two. Failures are reported, not fatal:
/// the lease path still recovers such a workspace on its own.
pub(super) fn refresh_free_workspaces(
    runner: &dyn CommandRunner,
    database_path: Option<&Path>,
    repo: &str,
    timeout: Duration,
) -> Result<(usize, usize)> {
    use crate::store::{EffectiveState, WorkspaceListFilter};
    let store = match database_path {
        Some(path) => Store::open_at(path)?,
        None => Store::open_default()?,
    };
    let free = |workspace_id: Option<&str>| {
        store.list_workspaces_filtered(&WorkspaceListFilter {
            repo: Some(repo),
            workspace_id,
            effective_state: Some(EffectiveState::Free),
            exclude_cleanup_marked: true,
            ..Default::default()
        })
    };
    let (mut refreshed, mut failed) = (0, 0);
    for workspace in free(None)? {
        // A lease may have claimed it since the listing.
        if free(Some(&workspace.workspace_id))?.is_empty() || !workspace.workspace_path.join(".jj").is_dir() {
            continue;
        }
        let refresh = gated_jj_invocation(&workspace.workspace_path, &["workspace", "update-stale"]);
        match runner.run_with_timeout(&refresh, timeout) {
            Ok(_) => refreshed += 1,
            Err(error) => {
                failed += 1;
                eprintln!(
                    "cube: store gc: {repo}: could not refresh the working copy of {} after the rewrite: {error}",
                    workspace.workspace_id
                );
            }
        }
    }
    Ok((refreshed, failed))
}

/// Settle a refresh record, under the exclusive gate, from the store's one
/// head. The record is written before publication, so the rewrite may never
/// have happened (the pass lost a race, or crashed first): then the head is
/// the original or a descendant of it, nothing was rewritten, and there is
/// nothing to refresh. A head on the rewrite is refreshed and verified. A head
/// on neither is unexplained and refused. The rewrite abandons the original's
/// history, so no head descends from both.
pub(crate) fn recover_refresh(
    runner: &dyn CommandRunner,
    source: &Path,
    original: &str,
    rewritten: &str,
    timeout: Duration,
) -> Result<()> {
    let head = single_head(source, rewritten, "when recovering a refresh")?;
    if head == rewritten || original == rewritten {
        return complete_refresh(runner, source, rewritten, timeout);
    }
    use crate::app::store_gc_integrity::descends_from_gate_held as descends;
    if head == original {
        return Ok(());
    }
    if descends(runner, source, rewritten, &head)? {
        return complete_refresh(runner, source, rewritten, timeout);
    }
    if descends(runner, source, original, &head)? {
        return Ok(());
    }
    Err(CubeError::InvalidArgument(format!(
        "the store at {} has head {head}, which descends from neither the rewrite {rewritten} nor the operation \
         {original} it replaced",
        source.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_heads_ignore_the_jj_lock_during_concurrent_commands() {
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join(".jj/repo/op_heads/heads");
        fs::create_dir_all(&heads).unwrap();
        fs::write(heads.join("aa"), b"").unwrap();
        fs::write(heads.join("bb"), b"").unwrap();
        fs::write(heads.join("lock"), b"").unwrap();
        assert_eq!(op_heads(dir.path()).unwrap(), ["aa", "bb"]);
        assert_eq!(crate::app::store_gc::count_op_heads(dir.path()).unwrap(), 2);
        fs::remove_file(heads.join("lock")).unwrap();
        assert_eq!(op_heads(dir.path()).unwrap(), ["aa", "bb"]);
    }

    #[test]
    fn prepared_heads_refuse_concurrent_progress_and_publish_only_the_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join(".jj/repo/op_heads/heads");
        fs::create_dir_all(&heads).unwrap();
        fs::write(heads.join("original"), b"").unwrap();
        let prepared = unprepared(dir.path(), "original", "rewritten");
        assert!(prepared.is_current(dir.path()).unwrap());
        fs::write(heads.join("concurrent"), b"").unwrap();
        assert!(!prepared.is_current(dir.path()).unwrap());
        fs::remove_file(heads.join("original")).unwrap();
        assert!(!prepared.is_current(dir.path()).unwrap());
        assert!(prepared.publish(dir.path(), false).is_err());
        assert_eq!(op_heads(dir.path()).unwrap(), ["concurrent"]);
        fs::remove_file(heads.join("concurrent")).unwrap();
        fs::write(heads.join("original"), b"").unwrap();
        prepared.publish(dir.path(), false).unwrap();
        assert_eq!(op_heads(dir.path()).unwrap(), ["rewritten"]);
    }

    /// A rewrite as preparation leaves it, without running jj.
    fn unprepared(store: &Path, original: &str, rewritten: &str) -> PreparedRewrite {
        let scratch = store.join(".jj").join(format!("{SCRATCH_PREFIX}test"));
        fs::create_dir_all(scratch.join(".jj/repo/op_store")).unwrap();
        PreparedRewrite::builder()
            .scratch(scratch)
            .original(original)
            .rewritten(rewritten)
            .produced(vec![rewritten.into()])
            .leave_for_sweep(true)
            .build()
    }

    #[test]
    fn publishing_gives_the_rewritten_head_the_index_of_the_head_it_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join(".jj/repo/op_heads/heads");
        fs::create_dir_all(&heads).unwrap();
        fs::write(heads.join("original"), b"").unwrap();
        // jj 0.26 and newer jj name the association differently; a shared
        // store holds both.
        for links in ["operations", "op_links"] {
            let links = dir.path().join(".jj/repo/index").join(links);
            fs::create_dir_all(&links).unwrap();
            fs::write(links.join("original"), links.display().to_string()).unwrap();
        }
        let prepared = unprepared(dir.path(), "original", "rewritten");
        prepared.publish(dir.path(), true).unwrap();
        for links in ["operations", "op_links"] {
            let links = dir.path().join(".jj/repo/index").join(links);
            assert_eq!(
                fs::read(links.join("rewritten")).unwrap(),
                fs::read(links.join("original")).unwrap()
            );
            let names: Vec<_> = fs::read_dir(&links).unwrap().map(|e| e.unwrap().file_name()).collect();
            assert_eq!(names.len(), 2, "no temporary file is left: {names:?}");
        }
    }

    #[test]
    fn a_refused_publication_leaves_no_index_entry_for_the_rewritten_head() {
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join(".jj/repo/op_heads/heads");
        fs::create_dir_all(&heads).unwrap();
        fs::write(heads.join("advanced"), b"").unwrap();
        let links = dir.path().join(".jj/repo/index/operations");
        fs::create_dir_all(&links).unwrap();
        fs::write(links.join("original"), b"segment").unwrap();
        let prepared = unprepared(dir.path(), "original", "rewritten");
        assert!(prepared.publish(dir.path(), true).is_err());
        assert!(!links.join("rewritten").exists());
        assert_eq!(op_heads(dir.path()).unwrap(), ["advanced"]);
    }

    #[test]
    fn an_unpublished_rewrite_keeps_its_scratch_for_the_next_pass_and_a_published_one_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let heads = dir.path().join(".jj/repo/op_heads/heads");
        fs::create_dir_all(&heads).unwrap();
        fs::write(heads.join("original"), b"").unwrap();
        drop(unprepared(dir.path(), "original", "rewritten"));
        assert!(has_leftover_scratch(dir.path()), "its operation files are still owed");
        let prepared = unprepared(dir.path(), "original", "rewritten");
        prepared.publish(dir.path(), false).unwrap();
        drop(prepared);
        assert!(!has_leftover_scratch(dir.path()));
    }
}
