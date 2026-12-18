//! Fetch coalescing against real fetches: the declared `jj` fetching over a
//! local transport from a bare upstream repository into one shared store
//! with several workspaces, all in a temp dir.
//!
//! Each caller fetches from its own workspace and its git subprocesses write
//! a `GIT_TRACE` log of their own, so a test counts the fetches, upload-pack
//! runs and connectivity checks (`git rev-list --objects ... --not --all`)
//! that actually happened. Independent helper processes execute the Cube
//! fetch path, including the real jj and git subprocesses.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use boss_engine_test_git::jj::JjRepo;
use tempfile::TempDir;

use crate::app::errors::Result;
use crate::app::fetch_coalesce::{
    coalesced_fetch_with, coalescing_enabled_from, enabled_by, fetch_key, requested_fetches,
};
use crate::app::jj::run_jj_network;
use crate::command_runner::{CommandInvocation, CommandRunner, RealCommandRunner};

/// Callers in the overlap scenario, as in the busiest observed sample.
const CALLERS: usize = 7;

/// Runs `jj` as the declared binary, with git's trace for this caller
/// written to `trace`.
struct TracedJj {
    binary: PathBuf,
    config: PathBuf,
    trace: Option<PathBuf>,
}

impl CommandRunner for TracedJj {
    fn run(&self, invocation: &CommandInvocation) -> Result<String> {
        let mut invocation = invocation.clone();
        if invocation.program == "jj" || Path::new(&invocation.program) == self.binary {
            invocation.program = self.binary.display().to_string();
            invocation
                .env
                .push(("JJ_CONFIG".to_owned(), self.config.display().to_string()));
            if let Some(trace) = &self.trace {
                invocation
                    .env
                    .push(("GIT_TRACE".to_owned(), trace.display().to_string()));
            }
        }
        RealCommandRunner.run(&invocation)
    }
}

/// A bare upstream and one jj store, not colocated, with `count` workspaces
/// whose `origin` is the upstream.
struct Store {
    dir: TempDir,
    upstream: PathBuf,
    workspaces: Vec<PathBuf>,
    binary: PathBuf,
    config: PathBuf,
}

impl Store {
    fn new(count: usize) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let layout = JjRepo::new(&dir.path().join("store"));
        let mut workspaces = vec![layout.repo.clone(), layout.worker, layout.replacement];
        for index in workspaces.len()..count {
            let path = dir.path().join("store").join(format!("ws-{index}"));
            JjRepo::run(
                &layout.repo,
                &[
                    "workspace",
                    "add",
                    path.to_str().unwrap(),
                    "--name",
                    &format!("ws-{index}"),
                    "-r",
                    "main",
                ],
            );
            workspaces.push(path);
        }
        workspaces.truncate(count);

        let upstream = dir.path().join("upstream.git");
        git(dir.path(), &["init", "-q", "--bare", upstream.to_str().unwrap()]);
        git(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        JjRepo::run(
            &layout.repo,
            &["git", "remote", "add", "origin", upstream.to_str().unwrap()],
        );
        // Keep background upkeep out of the counts.
        let store_config = layout.repo.join(".jj/repo/store/git/config");
        for (key, value) in [("maintenance.auto", "false"), ("gc.auto", "0")] {
            git(
                dir.path(),
                &["config", "-f", store_config.to_str().unwrap(), key, value],
            );
        }

        let binary = PathBuf::from(JjRepo::binary());
        let config = dir.path().join("jj-config.toml");
        let mut text = String::from("[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n");
        // Before 0.30 jj fetches in-process unless told to run git, which is
        // how production runs it and the only way git's trace sees a fetch.
        if git_utils::jj_compat::detected_version(binary.as_os_str()).unwrap().0 < 30 {
            text.push_str("[git]\nsubprocess = true\n");
        }
        std::fs::write(&config, text).unwrap();

        let store = Self {
            dir,
            upstream,
            workspaces,
            binary,
            config,
        };
        store.advance_upstream("first");
        store
    }

    /// A colocated jj store (`jj git init --colocate`) whose `.jj/repo/store/git`
    /// does not exist and `store/git_target` points to `../../../.git`.
    fn new_colocated(count: usize) -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        let binary = PathBuf::from(JjRepo::binary());
        let config = dir.path().join("jj-config.toml");
        let mut text = String::from("[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n");
        if git_utils::jj_compat::detected_version(binary.as_os_str()).unwrap().0 < 30 {
            text.push_str("[git]\nsubprocess = true\n");
        }
        std::fs::write(&config, text).unwrap();

        let jj_in = |cwd: &Path, args: &[&str]| {
            let output = Command::new(&binary)
                .args(args)
                .current_dir(cwd)
                .env("JJ_CONFIG", &config)
                .output()
                .expect("jj runs");
            assert!(
                output.status.success(),
                "jj {args:?} failed in {}: {}",
                cwd.display(),
                String::from_utf8_lossy(&output.stderr)
            );
        };

        jj_in(&source, &["git", "init", "--colocate"]);
        let upstream = dir.path().join("upstream.git");
        git(dir.path(), &["init", "-q", "--bare", upstream.to_str().unwrap()]);
        git(&upstream, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        jj_in(&source, &["git", "remote", "add", "origin", upstream.to_str().unwrap()]);
        let store_config = source.join(".git/config");
        for (key, value) in [("maintenance.auto", "false"), ("gc.auto", "0")] {
            git(
                dir.path(),
                &["config", "-f", store_config.to_str().unwrap(), key, value],
            );
        }

        let mut workspaces = vec![source.clone()];
        for index in 1..count {
            let path = dir.path().join(format!("ws-{index}"));
            jj_in(
                &source,
                &[
                    "workspace",
                    "add",
                    path.to_str().unwrap(),
                    "--name",
                    &format!("ws-{index}"),
                ],
            );
            workspaces.push(path);
        }

        let store = Self {
            dir,
            upstream,
            workspaces,
            binary,
            config,
        };
        store.advance_upstream("first");
        store
    }

    /// Commit on upstream `main` and return the new head.
    fn advance_upstream(&self, message: &str) -> String {
        let tree = git(&self.upstream, &["mktree"]);
        let parent = git_output(&self.upstream, &["rev-parse", "--verify", "-q", "refs/heads/main"]);
        let mut args = vec!["commit-tree", tree.as_str(), "-m", message];
        if let Some(parent) = parent.as_deref() {
            args.extend(["-p", parent]);
        }
        let head = git(&self.upstream, &args);
        git(&self.upstream, &["update-ref", "refs/heads/main", &head]);
        head
    }

    fn runner(&self, trace: Option<&str>) -> TracedJj {
        TracedJj {
            binary: self.binary.clone(),
            config: self.config.clone(),
            trace: trace.map(|name| self.dir.path().join("traces").join(name)),
        }
    }

    fn fetch_invocation(&self, workspace: usize) -> CommandInvocation {
        let mut invocation = RealCommandRunner::invocation(
            &self.workspaces[workspace],
            self.binary.to_str().unwrap(),
            &["git", "fetch"],
        );
        invocation
            .env
            .push(("JJ_CONFIG".into(), self.config.display().to_string()));
        invocation
    }

    /// `main@origin` as `workspace` sees it.
    fn remote_main(&self, workspace: usize) -> String {
        self.runner(None)
            .run(&RealCommandRunner::invocation(
                &self.workspaces[workspace],
                "jj",
                &["log", "--no-graph", "-r", "main@origin", "-T", "commit_id"],
            ))
            .expect("main@origin resolves")
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn trace_dir(&self) -> PathBuf {
        let dir = self.dir.path().join("traces");
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}

fn git(cwd: &Path, args: &[&str]) -> String {
    git_output(cwd, args).unwrap_or_else(|| panic!("git {args:?} failed in {}", cwd.display()))
}

fn git_output(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "Upstream")
        .env("GIT_AUTHOR_EMAIL", "upstream@example.invalid")
        .env("GIT_COMMITTER_NAME", "Upstream")
        .env("GIT_COMMITTER_EMAIL", "upstream@example.invalid")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("git runs");
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

fn wait_for(what: &str, mut condition: impl FnMut() -> bool) {
    let give_up = Instant::now() + Duration::from_secs(120);
    while !condition() {
        assert!(Instant::now() < give_up, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Git work recorded in the traces under `dir`.
#[derive(Debug, Default, PartialEq)]
struct Work {
    /// Callers whose own fetch ran.
    fetching_callers: usize,
    git_fetches: usize,
    upload_packs: usize,
    connectivity_checks: usize,
    /// Callers whose fetch failed. Uncoordinated fetches of one store race
    /// to update the same remote-tracking refs, and the losers fail.
    failed_callers: usize,
}

fn work_in(dir: &Path) -> Work {
    let mut work = Work::default();
    for entry in std::fs::read_dir(dir).unwrap() {
        let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        let count = |needle: &str| text.lines().filter(|line| line.contains(needle)).count();
        let fetches = count("built-in: git fetch");
        work.fetching_callers += usize::from(fetches > 0);
        work.git_fetches += fetches;
        work.upload_packs += count("built-in: git upload-pack");
        work.connectivity_checks += count("built-in: git rev-list");
    }
    work
}

/// A first caller has fetched (and seen the old head) but is still running
/// when the upstream advances and six more callers ask for the same fetch.
/// Returns the git work all seven did and how many of them failed.
fn overlapping_fetches(coalescing: bool) -> Work {
    let store = Store::new(CALLERS);
    let traces = store.trace_dir();
    let old_head = store.remote_main_after_setup();
    let (fetched, gate) = (store.marker("first-fetched"), store.marker("gate"));

    let mut first = spawn_fetch(&store, 0, coalescing, Some((&fetched, &gate)));
    wait_for("the first fetch", || fetched.exists());
    assert_eq!(store.remote_main(0), old_head);
    let new_head = store.advance_upstream("second");
    let mut later: Vec<_> = (1..CALLERS)
        .map(|index| spawn_fetch(&store, index, coalescing, None))
        .collect();
    if coalescing {
        wait_for("every process to ask", || {
            requested_fetches(&store.fetch_invocation(0)) == CALLERS as u64
        });
    }
    std::fs::write(&gate, "").unwrap();
    assert!(first.wait().unwrap().success());
    let mut failed_callers = 0;
    for (index, child) in later.iter_mut().enumerate() {
        if child.wait().unwrap().success() {
            assert_eq!(
                std::fs::read_to_string(store.marker(&format!("head-{}", index + 1))).unwrap(),
                new_head
            );
        } else {
            assert!(!coalescing, "coalesced caller failed");
            failed_callers += 1;
        }
    }
    let work = Work {
        failed_callers,
        ..work_in(&traces)
    };
    eprintln!(
        "fetch coalescing {}: {CALLERS} callers -> {work:?}",
        if coalescing { "on" } else { "off" }
    );
    work
}

impl Store {
    /// Fetch once, untraced, so `main@origin` exists before a scenario.
    fn remote_main_after_setup(&self) -> String {
        run_jj_network(&self.runner(None), None, &self.fetch_invocation(0)).expect("setup fetch");
        self.remote_main(0)
    }
}

#[test]
fn overlapping_fetches_of_one_store_share_one_run_that_started_after_they_asked() {
    let on = overlapping_fetches(true);
    let off = overlapping_fetches(false);

    // Off, every caller pays for its own fetch, as before coalescing.
    assert_eq!(off.fetching_callers, CALLERS, "{off:?}");
    // On, the first caller's run started before the other six asked, so it
    // cannot serve them; exactly one more run serves all six.
    assert_eq!(on.fetching_callers, 2, "{on:?}");
    assert_eq!(on.failed_callers, 0, "{on:?}");
    assert!(on.git_fetches < off.git_fetches, "on {on:?} off {off:?}");
    assert!(on.upload_packs < off.upload_packs, "on {on:?} off {off:?}");
    assert!(
        on.connectivity_checks < off.connectivity_checks,
        "on {on:?} off {off:?}"
    );
}

/// A leader whose fetch fails hands its error to nobody: one waiter fetches
/// again and serves the rest, and a later call fetches afresh.
#[test]
fn waiters_recover_from_a_failed_fetch_and_later_calls_fetch_afresh() {
    let store = Store::new(4);
    let traces = store.trace_dir();
    store.remote_main_after_setup();
    let head = store.advance_upstream("second");
    let away = store.marker("upstream-away");
    std::fs::rename(&store.upstream, &away).unwrap();
    let (failed, gate) = (store.marker("first-failed"), store.marker("gate"));

    let mut first = spawn_fetch(&store, 0, true, Some((&failed, &gate)));
    wait_for("first failed fetch", || failed.exists());
    std::fs::rename(&away, &store.upstream).unwrap();
    let mut waiters: Vec<_> = (1..4).map(|index| spawn_fetch(&store, index, true, None)).collect();
    wait_for("all processes queued", || {
        requested_fetches(&store.fetch_invocation(0)) == 4
    });
    std::fs::write(&gate, "").unwrap();
    assert!(!first.wait().unwrap().success());
    for (index, waiter) in waiters.iter_mut().enumerate() {
        assert!(waiter.wait().unwrap().success());
        assert_eq!(
            std::fs::read_to_string(store.marker(&format!("head-{}", index + 1))).unwrap(),
            head
        );
    }
    std::fs::remove_file(traces.join("caller-0")).unwrap();
    assert_eq!(work_in(&traces).fetching_callers, 1, "one waiter fetched for all three");

    // Nothing is cached past the run: the next call fetches, and sees a head
    // pushed after every earlier fetch finished.
    let newest = store.advance_upstream("third");
    let fetch = store.fetch_invocation(1);
    coalesced_fetch_with(true, None, &fetch, None, || {
        run_jj_network(&store.runner(Some("later")), None, &fetch)
    })
    .expect("later fetch");
    assert_eq!(store.remote_main(1), newest);
    assert_eq!(work_in(&traces).fetching_callers, 2);
}

/// Another store's fetch, or a different fetch of the same store, never waits
/// on an in-flight run.
#[test]
fn fetches_of_other_stores_or_other_remotes_do_not_wait() {
    let busy = Store::new(2);
    let other = Store::new(1);
    let (fetched, gate) = (busy.marker("fetched"), busy.marker("gate"));
    // Waiting on the busy store's run would end at this deadline instead.
    let deadline = || Some(Instant::now() + Duration::from_secs(60));

    std::thread::scope(|scope| {
        let leader = scope.spawn(|| {
            let fetch = busy.fetch_invocation(0);
            coalesced_fetch_with(true, None, &fetch, None, || {
                let out = run_jj_network(&busy.runner(None), None, &fetch)?;
                std::fs::write(&fetched, "").unwrap();
                wait_for("the gate", || gate.exists());
                Ok(out)
            })
        });
        wait_for("the busy store's fetch", || fetched.exists());

        let elsewhere = other.fetch_invocation(0);
        coalesced_fetch_with(true, None, &elsewhere, deadline(), || {
            run_jj_network(&other.runner(None), None, &elsewhere)
        })
        .expect("another store fetches without waiting");

        let other_remote = Store::new(1);
        JjRepo::run(
            &busy.workspaces[0],
            &["git", "remote", "add", "other", other_remote.upstream.to_str().unwrap()],
        );
        let mut by_remote = RealCommandRunner::invocation(
            &busy.workspaces[1],
            busy.binary.to_str().unwrap(),
            &["git", "fetch", "--remote", "other"],
        );
        by_remote
            .env
            .push(("JJ_CONFIG".into(), busy.config.display().to_string()));
        coalesced_fetch_with(true, None, &by_remote, deadline(), || {
            run_jj_network(&busy.runner(None), None, &by_remote)
        })
        .expect("a different remote of the same store does not wait");

        std::fs::write(&gate, "").unwrap();
        leader.join().unwrap().expect("leader");
    });
}

#[test]
fn colocated_store_coalesces_fetches_and_isolates_repo_git_config() {
    let store = Store::new_colocated(3);
    let shared_repo = crate::lock::shared_repo_dir(&store.workspaces[1]).unwrap();
    assert!(
        !shared_repo.join("store/git").exists(),
        "colocated store should not have store/git"
    );
    let git_dir = crate::lock::shared_git_dir(&store.workspaces[1]).unwrap();
    assert_eq!(
        git_dir,
        std::fs::canonicalize(store.workspaces[0].join(".git")).unwrap()
    );

    let before_key = fetch_key(&store.fetch_invocation(1), None).expect("colocated fetch key");
    git(
        store.dir.path(),
        &[
            "config",
            "-f",
            git_dir.join("config").to_str().unwrap(),
            "fetch.prune",
            "true",
        ],
    );
    let after_key = fetch_key(&store.fetch_invocation(1), None).expect("colocated fetch key after git config edit");
    assert_ne!(
        before_key, after_key,
        "repo-level .git/config changes must change the fetch key"
    );

    let traces = store.trace_dir();
    store.remote_main_after_setup();
    let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));
    let mut first = spawn_fetch(&store, 0, true, Some((&fetched, &gate)));
    wait_for("first colocated fetch", || fetched.exists());
    let new_head = store.advance_upstream("second");
    let mut second = spawn_fetch(&store, 1, true, None);
    let mut third = spawn_fetch(&store, 2, true, None);
    wait_for("colocated waiters queued", || {
        requested_fetches(&store.fetch_invocation(0)) == 3
    });
    std::fs::write(&gate, "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
    assert!(third.wait().unwrap().success());
    assert_eq!(std::fs::read_to_string(store.marker("head-1")).unwrap(), new_head);
    assert_eq!(std::fs::read_to_string(store.marker("head-2")).unwrap(), new_head);
    assert_eq!(
        work_in(&traces).fetching_callers,
        2,
        "first caller plus one shared fetch for both waiters"
    );
}

#[test]
fn bare_fetch_coalesces_with_explicit_origin_under_default_git_fetch() {
    let store = Store::new(3);
    let traces = store.trace_dir();
    store.remote_main_after_setup();
    let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));

    let mut first = spawn_fetch(&store, 0, true, Some((&fetched, &gate)));
    wait_for("first fetch", || fetched.exists());
    let new_head = store.advance_upstream("second");
    let mut bare_waiter = spawn_fetch(&store, 1, true, None);
    let mut explicit_origin_waiter =
        process_tests::spawn_fetch_with_args(&store, 2, &["git", "fetch", "--remote", "origin"], &[]);
    wait_for("both bare and --remote origin waiters queued", || {
        requested_fetches(&store.fetch_invocation(0)) == 3
    });
    std::fs::write(&gate, "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(bare_waiter.wait().unwrap().success());
    assert!(explicit_origin_waiter.wait().unwrap().success());
    assert_eq!(std::fs::read_to_string(store.marker("head-1")).unwrap(), new_head);
    assert_eq!(std::fs::read_to_string(store.marker("head-2")).unwrap(), new_head);
    assert_eq!(
        work_in(&traces).fetching_callers,
        2,
        "bare `jj git fetch` and `jj git fetch --remote origin` should share one run"
    );
}

#[test]
fn distinct_path_and_home_coalesce_when_effective_config_matches() {
    let store = Store::new(3);
    let traces = store.trace_dir();
    store.remote_main_after_setup();
    let (fetched, gate) = (store.marker("fetched"), store.marker("gate"));

    let home_a = store.marker("home-a");
    let home_b = store.marker("home-b");
    let xdg_a = store.marker("xdg-a");
    let xdg_b = store.marker("xdg-b");
    let extra_bin = store.marker("worker-bin");
    for dir in [&home_a, &home_b, &xdg_a, &xdg_b, &extra_bin] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let current_path = std::env::var("PATH").unwrap_or_default();
    let worker_path = format!("{}:{current_path}", extra_bin.display());

    let mut first = spawn_fetch(&store, 0, true, Some((&fetched, &gate)));
    wait_for("first fetch", || fetched.exists());
    let new_head = store.advance_upstream("second");
    let mut waiter_a = process_tests::spawn_fetch_with_args(
        &store,
        1,
        &["git", "fetch"],
        &[
            ("HOME", home_a.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg_a.to_str().unwrap()),
        ],
    );
    let mut waiter_b = process_tests::spawn_fetch_with_args(
        &store,
        2,
        &["git", "fetch", "--remote", "origin"],
        &[
            ("HOME", home_b.to_str().unwrap()),
            ("XDG_CONFIG_HOME", xdg_b.to_str().unwrap()),
            ("PATH", &worker_path),
        ],
    );
    wait_for("scoped-home and sanitized-path waiters queued", || {
        requested_fetches(&store.fetch_invocation(0)) == 3
    });
    std::fs::write(&gate, "").unwrap();
    assert!(first.wait().unwrap().success());
    assert!(waiter_a.wait().unwrap().success());
    assert!(waiter_b.wait().unwrap().success());
    assert_eq!(std::fs::read_to_string(store.marker("head-1")).unwrap(), new_head);
    assert_eq!(std::fs::read_to_string(store.marker("head-2")).unwrap(), new_head);
    assert_eq!(
        work_in(&traces).fetching_callers,
        2,
        "callers with distinct HOME/XDG/PATH but identical effective config should coalesce"
    );

    // If a distinct HOME actually changes effective git config, keys must diverge.
    std::fs::write(home_b.join(".gitconfig"), "[fetch]\n\tprune = true\n").unwrap();
    let mut inv_a = store.fetch_invocation(1);
    inv_a.env.push(("HOME".into(), home_a.display().to_string()));
    let mut inv_b = store.fetch_invocation(2);
    inv_b.env.push(("HOME".into(), home_b.display().to_string()));
    assert_ne!(
        fetch_key(&inv_a, None),
        fetch_key(&inv_b, None),
        "different effective git config under HOME must stay isolated"
    );
}

#[test]
fn explicit_coalescing_env_overrides_flags_file() {
    let dir = tempfile::tempdir().unwrap();
    let flags_on = dir.path().join("flags-on.toml");
    let flags_off = dir.path().join("flags-off.toml");
    let flags_missing = dir.path().join("missing.toml");
    std::fs::write(&flags_on, "cube_fetch_coalescing = true\n").unwrap();
    std::fs::write(&flags_off, "cube_fetch_coalescing = false\n").unwrap();

    assert!(!coalescing_enabled_from(Some("0"), Some(flags_on.as_os_str())));
    assert!(!coalescing_enabled_from(Some("0"), Some(flags_missing.as_os_str())));
    assert!(coalescing_enabled_from(Some("1"), Some(flags_off.as_os_str())));
    assert!(!coalescing_enabled_from(None, Some(flags_off.as_os_str())));
    assert!(!coalescing_enabled_from(Some(""), Some(flags_off.as_os_str())));
    assert!(coalescing_enabled_from(None, Some(flags_on.as_os_str())));
    assert!(coalescing_enabled_from(None, Some(flags_missing.as_os_str())));
}

#[test]
fn only_an_explicit_off_disables_coalescing() {
    for off in ["0", "false", "OFF", " no "] {
        assert!(!enabled_by(Some(off)), "{off:?}");
    }
    for on in [None, Some("1"), Some("true"), Some("")] {
        assert!(enabled_by(on), "{on:?}");
    }
}

mod process_tests;
use process_tests::spawn_fetch;
