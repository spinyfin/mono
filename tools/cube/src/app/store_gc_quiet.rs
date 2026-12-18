//! What a store-upkeep pass waits for, and how it gets a window on a store
//! that is never idle on its own.
//!
//! Three things live here, all behind runtime switches that default on:
//!
//! - **Per-store quiet.** The rewrite needs an instant with no `jj` process
//!   on *this* store. A `jj` in another repo's workspace cannot load this
//!   store's operation heads, so it is not counted: [`StoreQuiet`] reads the
//!   process table and keeps only `jj` processes whose working directory, or
//!   `-R`/`--repository` argument, resolves to this store. A process whose
//!   directory cannot be read counts as busy, and so does a table that
//!   cannot be read at all: the pass retries, it never fails on the probe.
//! - **The lease hold.** A store busy enough that no pass converges gets a
//!   bounded window: [`LeaseHold`] makes new `cube workspace lease` calls on
//!   that repo wait (never fail) for at most [`LEASE_HOLD_MAX`], so cube's
//!   own traffic drains while the pass catches its rewrite up and publishes
//!   it. Nothing is signalled or stopped; workers' own `jj` commands keep
//!   running and the publication still compares the operation head.
//! - **The switches.** [`CONVERGE_ENV`] turns the converging pass off and
//!   restores the host-wide probe and bounded re-preparation;
//!   [`LEASE_HOLD_ENV`] turns only the lease hold off.
//!
//! # Limits and what they were measured against
//!
//! Measured on the busiest store (mono, 34 workers) over the 3 days to
//! 2026-12-17: 20,730 operations (4.8/min mean, 21.5/min in the peak hour,
//! 71 in the busiest minute). Gaps of 60s or more between operations occur
//! 263 times and cover 64% of wall time; gaps of 180s or more, which the
//! previous prepare-then-publish needed, occur 57 times, mostly at night.
//! Catching a prepared rewrite up with the live head took 32-48s on a copy of
//! that store's 64,830 reachable operations, about what the first rewrite
//! takes, so publication needs one gap of roughly a minute. Leases over 11
//! days: 39 per active hour median, 138 max, 12 in the busiest minute (p99
//! 7); a lease's own jj work took 7s median, 26s at p95 and 45s at p99.
//!
//! - [`ESCALATE_OPERATIONS`] = 40,000 reachable operations. The 3-day keep
//!   window holds about 21k at the measured rate and a maintained store sits
//!   at 25-30k just before its daily pass, so 40k means more than a day of
//!   upkeep was missed.
//! - [`ESCALATE_BUSY_PASSES`] = 2 consecutive passes that found the store
//!   busy. Busy passes retry within the hour, so this is about two hours.
//! - [`LEASE_HOLD_MAX`] = 60s: one catch-up at the measured size plus the
//!   publication. A pass takes the hold at most once, and busy passes retry
//!   hourly, so leases on one repo are held for at most a minute an hour. At
//!   the measured peak a full hold delays at most 12 leases.
//! - [`LEASE_HOLD_WAIT`] = 45s. The engine allows a lease 90s (80s on the
//!   transport), so a lease that waited the whole bound still has 35s, more
//!   than the 26s a lease needs at p95. A lease that waited the bound goes
//!   ahead while the hold is still up; the publication's head comparison
//!   keeps that safe, at the cost of that pass's window.
//! - [`CONVERGE_BUDGET`] = 10 minutes of waiting and catching up before a
//!   pass gives the window up (and escalates, when it may).
//! - [`STAGGER_SECS`] = 30s between the daily passes of different repos, so
//!   they do not all want the host-wide maintenance gate at the same instant.
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use fs4::fs_std::FileExt;
use workspace_procs::{LiveProcess, WorkspaceProcessTable};

use crate::app::errors::{CubeError, Result};
use crate::lock::shared_repo_dir;

/// `0`, `false`, `off` or `no` restores the previous pass: a host-wide `jj`
/// probe and at most three re-preparations. Anything else, or unset, is on.
pub(crate) const CONVERGE_ENV: &str = "CUBE_STORE_GC_CONVERGE";

/// `0`, `false`, `off` or `no` stops a pass from holding leases and stops
/// `cube workspace lease` from waiting on a hold. Anything else is on.
pub(crate) const LEASE_HOLD_ENV: &str = "CUBE_STORE_GC_LEASE_HOLD";

/// Reachable operations at which a pass takes the lease hold straight away.
pub(crate) const ESCALATE_OPERATIONS: u64 = 40_000;

/// Consecutive busy passes after which the next one takes the lease hold.
pub(crate) const ESCALATE_BUSY_PASSES: i64 = 2;

/// The longest a pass holds new leases on its repo.
pub(crate) const LEASE_HOLD_MAX: Duration = Duration::from_secs(60);

/// How long a lease waits on a hold before going ahead regardless. Shorter
/// than [`LEASE_HOLD_MAX`]: a lease must keep enough of the engine's budget
/// to do its own work after the wait.
pub(crate) const LEASE_HOLD_WAIT: Duration = Duration::from_secs(45);

const LEASE_HOLD_POLL: Duration = Duration::from_millis(100);

/// Overall bound on catching a prepared rewrite up with a store that keeps
/// advancing, across every catch-up of one pass.
pub(crate) const CONVERGE_BUDGET: Duration = Duration::from_secs(10 * 60);

/// Delay between the detached daily passes one pool-GC run starts.
pub(crate) const STAGGER_SECS: u64 = 30;

/// A default-on switch: only an explicit off value turns it off.
pub(crate) fn switch_on(value: Option<&str>) -> bool {
    !matches!(
        value.map(|value| value.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "off" | "no")
    )
}

pub(crate) fn converge_enabled() -> bool {
    #[cfg(test)]
    if let Some(on) = CONVERGE_IN_TEST.get() {
        return on;
    }
    switch_on(std::env::var(CONVERGE_ENV).ok().as_deref())
}

#[cfg(test)]
thread_local! {
    static CONVERGE_IN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Sets [`CONVERGE_ENV`]'s switch for the calling test's thread until it is
/// dropped. The environment itself is shared by every test in the binary.
#[cfg(test)]
pub(crate) struct ConvergeInTest(Option<bool>);

#[cfg(test)]
impl ConvergeInTest {
    pub(crate) fn set(on: bool) -> Self {
        Self(CONVERGE_IN_TEST.replace(Some(on)))
    }
}

#[cfg(test)]
impl Drop for ConvergeInTest {
    fn drop(&mut self) {
        CONVERGE_IN_TEST.set(self.0);
    }
}

pub(crate) fn lease_hold_enabled() -> bool {
    switch_on(std::env::var(LEASE_HOLD_ENV).ok().as_deref())
}

/// Whether a pass should take the lease hold: the log is past the point a
/// maintained store reaches, or the store was busy on the passes before.
pub(crate) fn should_escalate(operations: u64, consecutive_busy: i64) -> bool {
    operations >= ESCALATE_OPERATIONS || consecutive_busy >= ESCALATE_BUSY_PASSES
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

/// The file a pass locks to hold new leases on `repo`.
pub(crate) fn lease_hold_path(repo: &str, database_path: Option<&Path>) -> Result<PathBuf> {
    let data_dir = match database_path.and_then(Path::parent) {
        Some(parent) => parent.to_path_buf(),
        None => crate::paths::data_dir()?,
    };
    Ok(data_dir.join("locks").join(format!("{repo}.store-gc-lease-hold.lock")))
}

fn lock_io(path: &Path) -> impl Fn(std::io::Error) -> CubeError + '_ {
    move |source| CubeError::LockIo {
        path: path.to_path_buf(),
        source,
    }
}

/// New leases on one repo are waiting while this exists. It releases itself
/// when dropped, when its process dies (the lock is an flock), and at its
/// deadline even if the pass is still busy: the bound does not depend on the
/// pass making progress.
pub(crate) struct LeaseHold {
    release: Option<mpsc::Sender<()>>,
    releaser: Option<JoinHandle<()>>,
    deadline: Instant,
    started: Instant,
}

impl LeaseHold {
    /// Take the hold for at most `max`. `None` when another process has it.
    pub(crate) fn acquire(path: &Path, max: Duration) -> Result<Option<Self>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(lock_io(parent))?;
        }
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(path)
            .map_err(lock_io(path))?;
        // Leases probe the file with a shared lock for an instant, so allow
        // for one being in that instant.
        let started = Instant::now();
        while !FileExt::try_lock_exclusive(&file).map_err(lock_io(path))? {
            if started.elapsed() >= Duration::from_secs(1) {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = Instant::now();
        let (release, released) = mpsc::channel::<()>();
        let releaser = std::thread::spawn(move || {
            // Either the pass finished or the deadline passed: unlock.
            let _ = released.recv_timeout(max);
            drop(file);
        });
        Ok(Some(Self {
            release: Some(release),
            releaser: Some(releaser),
            deadline: started + max,
            started,
        }))
    }

    /// Time left before the hold releases itself.
    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// How long leases have been held, capped at the hold's bound.
    pub(crate) fn held(&self) -> Duration {
        self.started.elapsed().min(self.deadline - self.started)
    }
}

impl Drop for LeaseHold {
    fn drop(&mut self) {
        drop(self.release.take());
        if let Some(releaser) = self.releaser.take() {
            let _ = releaser.join();
        }
    }
}

fn hold_is_free(file: &File, path: &Path) -> Result<bool> {
    let free = FileExt::try_lock_shared(file).map_err(lock_io(path))?;
    if free {
        FileExt::unlock(file).map_err(lock_io(path))?;
    }
    Ok(free)
}

/// Wait while a pass holds leases on the repo, for at most `max_wait`, and
/// report how long that was. The caller then leases as usual: a hold never
/// turns into an error, and one that outlives `max_wait` is not waited on.
pub(crate) fn wait_for_lease_hold(path: &Path, max_wait: Duration) -> Result<Duration> {
    let file = match File::open(path) {
        Ok(file) => file,
        // No pass has ever held leases on this repo.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Duration::ZERO),
        Err(error) => return Err(lock_io(path)(error)),
    };
    let started = Instant::now();
    let mut announced = false;
    while !hold_is_free(&file, path)? {
        if started.elapsed() >= max_wait {
            break;
        }
        if !announced {
            eprintln!("cube: shared-store upkeep is publishing; this lease waits for it (at most {max_wait:?})");
            announced = true;
        }
        std::thread::sleep(LEASE_HOLD_POLL.min(max_wait));
    }
    Ok(if announced { started.elapsed() } else { Duration::ZERO })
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
    }

    #[test]
    fn a_pass_escalates_on_a_long_log_or_repeated_busy_passes() {
        assert!(!should_escalate(ESCALATE_OPERATIONS - 1, ESCALATE_BUSY_PASSES - 1));
        assert!(should_escalate(ESCALATE_OPERATIONS, 0));
        assert!(should_escalate(0, ESCALATE_BUSY_PASSES));
    }

    #[test]
    fn a_lease_waits_for_a_hold_and_proceeds_when_it_is_released() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("locks/mono.store-gc-lease-hold.lock");
        // No hold has ever existed: nothing to wait for, nothing created.
        assert_eq!(
            wait_for_lease_hold(&path, Duration::from_secs(5)).expect("no hold"),
            Duration::ZERO
        );
        assert!(!path.exists());

        let hold = LeaseHold::acquire(&path, Duration::from_secs(30))
            .expect("acquire")
            .expect("hold is free");
        assert!(
            LeaseHold::acquire(&path, Duration::from_secs(30))
                .expect("second")
                .is_none()
        );
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(hold);
        });
        let waited = wait_for_lease_hold(&path, Duration::from_secs(20)).expect("wait");
        releaser.join().expect("releaser");
        assert!(
            waited >= Duration::from_millis(200),
            "the lease waited for the hold: {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(10),
            "the lease resumed once the hold was dropped: {waited:?}"
        );
    }

    #[test]
    fn a_hold_releases_itself_at_its_deadline_even_if_never_dropped() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("hold.lock");
        let hold = LeaseHold::acquire(&path, Duration::from_millis(200))
            .expect("acquire")
            .expect("hold is free");
        // The pass is "stuck": the hold stays alive for the whole wait.
        let waited = wait_for_lease_hold(&path, Duration::from_secs(20)).expect("wait");
        assert!(
            waited < Duration::from_secs(10),
            "released at the deadline, not at the wait bound: {waited:?}"
        );
        assert_eq!(hold.remaining(), Duration::ZERO);
        assert!(hold.held() <= Duration::from_millis(200));
    }

    #[test]
    fn a_lease_never_waits_past_its_bound_or_fails_on_a_hold() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("hold.lock");
        let _hold = LeaseHold::acquire(&path, Duration::from_secs(30))
            .expect("acquire")
            .expect("hold is free");
        let waited = wait_for_lease_hold(&path, Duration::from_millis(150)).expect("a held lease is not an error");
        assert!(
            waited >= Duration::from_millis(150) && waited < Duration::from_secs(10),
            "{waited:?}"
        );
    }
}
