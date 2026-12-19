//! Cheap per-store busy probe for shared-store upkeep.
//!
//! Store upkeep runs jj's own `jj op abandon` and `jj util gc` in place.
//! Before starting (and before switching `util gc` from jj's default two-week
//! expiry to `--expire now`), the pass checks whether any `jj` process is
//! currently operating on *this* store. A `jj` in another repo's workspace
//! cannot load this store's operation heads, so it is not counted:
//! [`StoreQuiet`] reads the process table and keeps only `jj` processes whose
//! working directory, or `-R`/`--repository` argument, resolves to this store.
//! Processes whose identity, arguments, or directory cannot be inspected count
//! as busy, and so does an unreadable process table: the pass skips and retries
//! on a later Cube invocation rather than failing on the probe.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use workspace_procs::{LiveProcess, WorkspaceProcessTable};

use crate::app::errors::{CubeError, Result};
use crate::lock::shared_repo_dir;

/// `0`, `false`, `off` or `no` turns off automatic store upkeep: the pool
/// pass does not start detached `cube repo gc` children, and a busy store
/// does not make the next lease run a full pool-GC pass early. Anything
/// else, or unset, is on. Manual `cube repo gc` is unchanged.
pub(crate) const STORE_GC_ENV: &str = "CUBE_STORE_GC";

/// `0`, `false`, `off` or `no` restores the host-wide `ps` probe instead of
/// per-store process inspection. Anything else, or unset, is on.
pub(crate) const PER_STORE_QUIET_ENV: &str = "CUBE_STORE_GC_PER_STORE_QUIET";

/// Delay between the detached daily passes one pool-GC run starts, so multiple
/// due repos do not all reach the host-wide maintenance gate at the same instant.
pub(crate) const STAGGER_SECS: u64 = 30;

/// A default-on switch: only an explicit off value turns it off.
pub(crate) fn switch_on(value: Option<&str>) -> bool {
    !matches!(
        value.map(|value| value.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

pub(crate) fn store_gc_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = STORE_GC_IN_TEST.get() {
        return on;
    }
    switch_on(std::env::var(STORE_GC_ENV).ok().as_deref())
}

pub(crate) fn per_store_quiet_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = PER_STORE_QUIET_IN_TEST.get() {
        return on;
    }
    switch_on(std::env::var(PER_STORE_QUIET_ENV).ok().as_deref())
}

#[cfg(test)]
thread_local! {
    static STORE_GC_IN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    static PER_STORE_QUIET_IN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Sets [`STORE_GC_ENV`]'s switch for the calling test's thread until it is
/// dropped. The environment itself is shared by every test in the binary.
#[cfg(test)]
pub(crate) struct StoreGcInTest(Option<bool>);

#[cfg(test)]
impl StoreGcInTest {
    pub(crate) fn set(on: bool) -> Self {
        Self(STORE_GC_IN_TEST.replace(Some(on)))
    }
}

#[cfg(test)]
impl Drop for StoreGcInTest {
    fn drop(&mut self) {
        STORE_GC_IN_TEST.set(self.0);
    }
}

/// Sets [`PER_STORE_QUIET_ENV`]'s switch for the calling test's thread until it
/// is dropped. The environment itself is shared by every test in the binary.
#[cfg(test)]
pub(crate) struct PerStoreQuietInTest(Option<bool>);

#[cfg(test)]
impl PerStoreQuietInTest {
    pub(crate) fn set(on: bool) -> Self {
        Self(PER_STORE_QUIET_IN_TEST.replace(Some(on)))
    }
}

#[cfg(test)]
impl Drop for PerStoreQuietInTest {
    fn drop(&mut self) {
        PER_STORE_QUIET_IN_TEST.set(self.0);
    }
}

fn is_jj(process: &LiveProcess) -> bool {
    let named = |name: &str| Path::new(name).file_name().is_some_and(|file| file == "jj");
    named(&process.command) || process.argv.first().is_some_and(|program| named(program))
}

/// Directories a `jj` process may be operating on: where it runs, and any
/// `-R`/`--repository` it was given.
fn target_dirs(process: &LiveProcess, cwd: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![cwd.to_path_buf()];
    let mut args = process.argv.iter().skip(1);
    while let Some(arg) = args.next() {
        let named = if arg == "-R" || arg == "--repository" {
            args.next().map(String::as_str)
        } else if let Some(value) = arg.strip_prefix("--repository=") {
            Some(value)
        } else {
            arg.strip_prefix("-R").filter(|value| !value.is_empty())
        };
        if let Some(named) = named {
            dirs.push(cwd.join(named));
        }
    }
    dirs
}

/// Whether `dir` is inside a workspace of the store at `store_repo`. A
/// workspace that cannot be resolved counts as this store's.
fn dir_is_on_store(dir: &Path, source: &Path, store_repo: &Path) -> bool {
    if dir.starts_with(source) {
        return true;
    }
    match shared_repo_dir(dir) {
        Ok(repo) => repo == store_repo,
        Err(_) => dir.ancestors().any(|ancestor| ancestor.join(".jj").exists()),
    }
}

/// The `jj` processes in `processes` that operate on the store checked out
/// at `source`, whose canonical `.jj/repo` is `store_repo`.
pub(crate) fn jj_processes_on_store<'a>(
    processes: &'a [LiveProcess],
    source: &Path,
    store_repo: &Path,
) -> Vec<&'a LiveProcess> {
    processes
        .iter()
        // A live process whose identity could not be inspected may be jj.
        .filter(|process| is_jj(process) || process.command.starts_with("uninspectable:"))
        .filter(|process| {
            if process.command.starts_with("uninspectable:") || process.argv.is_empty() {
                // Even a cwd in another store cannot rule out an unreadable -R.
                return true;
            }
            match &process.cwd {
                // Unknown directory: it may be this store's.
                None => true,
                Some(cwd) => target_dirs(process, cwd)
                    .iter()
                    .any(|dir| dir_is_on_store(dir, source, store_repo)),
            }
        })
        .collect()
}

/// Observes whether any `jj` process is operating on one store.
pub(crate) struct StoreQuiet<'a> {
    processes: &'a dyn WorkspaceProcessTable,
    source: PathBuf,
    store_repo: PathBuf,
}

impl<'a> StoreQuiet<'a> {
    pub(crate) fn new(processes: &'a dyn WorkspaceProcessTable, source: &Path) -> Result<Self> {
        Ok(Self {
            processes,
            source: std::fs::canonicalize(source).map_err(CubeError::Io)?,
            store_repo: shared_repo_dir(source)?,
        })
    }

    /// How many `jj` processes are on the store, or `None` when the process
    /// table could not be read, which the caller treats as busy.
    pub(crate) fn busy(&self) -> Option<usize> {
        let own = self.processes.own_pid();
        match self.processes.list() {
            Ok(processes) => Some(
                jj_processes_on_store(&processes, &self.source, &self.store_repo)
                    .into_iter()
                    .filter(|process| process.pid != own)
                    .count(),
            ),
            Err(error) => {
                eprintln!("cube: store gc: the process table could not be read, treating the store as busy: {error}");
                None
            }
        }
    }

    pub(crate) fn is_quiet(&self) -> bool {
        self.busy() == Some(0)
    }

    /// Poll until the store is quiet or `timeout` runs out.
    pub(crate) fn wait(&self, timeout: Duration, poll: Duration) -> bool {
        let started = Instant::now();
        let mut announced = false;
        loop {
            let busy = self.busy();
            if busy == Some(0) {
                return true;
            }
            if !announced {
                if let Some(count) = busy {
                    eprintln!(
                        "cube: store gc: waiting for {count} jj process(es) on this store to finish before \
                         maintaining the op log"
                    );
                }
                announced = true;
            }
            if started.elapsed() + poll >= timeout {
                return false;
            }
            std::thread::sleep(poll);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use workspace_procs_testing::{StaticProcessTable, UnreadableTable, fake_process};

    /// A store with one secondary workspace and, beside it, another store.
    struct Stores {
        _temp: tempfile::TempDir,
        source: PathBuf,
        workspace: PathBuf,
        other: PathBuf,
    }

    fn stores() -> Stores {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(temp.path()).expect("canonical tempdir");
        let source = root.join("repos/mono");
        let workspace = root.join("workspaces/mono-agent-001");
        let other = root.join("repos/flunge");
        std::fs::create_dir_all(source.join(".jj/repo")).expect("source store");
        std::fs::create_dir_all(other.join(".jj/repo")).expect("other store");
        std::fs::create_dir_all(workspace.join(".jj")).expect("workspace");
        std::fs::create_dir_all(workspace.join("tools/cube")).expect("workspace subdir");
        // A secondary workspace names its store in a pointer file.
        std::fs::write(
            workspace.join(".jj/repo"),
            source.join(".jj/repo").to_string_lossy().as_bytes(),
        )
        .expect("pointer");
        Stores {
            _temp: temp,
            source,
            workspace,
            other,
        }
    }

    fn jj_in(pid: i32, cwd: &Path, args: &[&str]) -> LiveProcess {
        let mut process = fake_process(pid, 1, "jj", Some(cwd.to_string_lossy().as_ref()));
        process.argv.extend(args.iter().map(|arg| (*arg).to_string()));
        process
    }

    fn busy(stores: &Stores, processes: Vec<LiveProcess>) -> Option<usize> {
        let table = StaticProcessTable::new(processes, 900);
        StoreQuiet::new(&table, &stores.source).expect("probe").busy()
    }

    #[test]
    fn a_jj_in_another_store_does_not_make_this_store_busy() {
        let stores = stores();
        let elsewhere = jj_in(10, &stores.other, &["git", "fetch"]);
        let not_jj = fake_process(11, 1, "zsh", Some(stores.workspace.to_string_lossy().as_ref()));
        assert_eq!(busy(&stores, vec![elsewhere, not_jj]), Some(0));
    }

    #[test]
    fn a_jj_in_the_source_or_any_of_its_workspaces_makes_the_store_busy() {
        let stores = stores();
        assert_eq!(busy(&stores, vec![jj_in(10, &stores.source, &["status"])]), Some(1));
        let nested = stores.workspace.join("tools/cube");
        assert_eq!(busy(&stores, vec![jj_in(11, &nested, &["log"])]), Some(1));
    }

    #[test]
    fn a_jj_pointed_at_the_store_from_elsewhere_makes_it_busy() {
        let stores = stores();
        let workspace = stores.workspace.to_string_lossy().into_owned();
        let long_form = format!("--repository={workspace}");
        let attached = format!("-R{workspace}");
        for args in [
            vec!["-R", workspace.as_str(), "status"],
            vec!["--repository", workspace.as_str(), "status"],
            vec!["status", long_form.as_str()],
            vec![attached.as_str(), "status"],
        ] {
            assert_eq!(
                busy(&stores, vec![jj_in(10, &stores.other, &args)]),
                Some(1),
                "{args:?} names this store"
            );
        }
        // A relative `-R` resolves against the process's directory.
        let beside = stores.workspace.parent().expect("workspaces dir");
        assert_eq!(
            busy(&stores, vec![jj_in(11, beside, &["-R", "mono-agent-001", "log"])]),
            Some(1)
        );
    }

    #[test]
    fn a_jj_whose_directory_is_unknown_counts_as_busy() {
        let stores = stores();
        assert_eq!(busy(&stores, vec![fake_process(10, 1, "jj", None)]), Some(1));
    }

    #[test]
    fn unreadable_identity_or_arguments_cannot_establish_quiescence() {
        let stores = stores();
        let unknown = fake_process(10, 1, "uninspectable: permission denied", None);
        assert_eq!(busy(&stores, vec![unknown]), Some(1));

        let mut unreadable_args = jj_in(11, &stores.other, &["status"]);
        unreadable_args.argv.clear();
        assert_eq!(busy(&stores, vec![unreadable_args]), Some(1));
    }

    #[test]
    fn the_probing_process_does_not_count_itself() {
        let stores = stores();
        let table = StaticProcessTable::new(vec![jj_in(900, &stores.source, &["status"])], 900);
        assert!(StoreQuiet::new(&table, &stores.source).expect("probe").is_quiet());
    }

    #[test]
    fn an_unreadable_process_table_is_busy_not_an_error() {
        let stores = stores();
        let probe = StoreQuiet::new(&UnreadableTable, &stores.source).expect("probe");
        assert_eq!(probe.busy(), None);
        assert!(!probe.is_quiet());
        assert!(!probe.wait(Duration::from_millis(20), Duration::from_millis(5)));
    }

    #[test]
    fn switches_default_on_and_only_an_explicit_off_value_turns_them_off() {
        for on in [None, Some(""), Some("1"), Some("true"), Some("on"), Some("anything")] {
            assert!(switch_on(on), "{on:?} leaves the switch on");
        }
        for off in ["0", "false", "FALSE", " off ", "no"] {
            assert!(!switch_on(Some(off)), "{off:?} turns the switch off");
        }
        let _on = StoreGcInTest::set(true);
        assert!(store_gc_enabled());
        drop(_on);
        let _off = StoreGcInTest::set(false);
        assert!(!store_gc_enabled());
    }
}
