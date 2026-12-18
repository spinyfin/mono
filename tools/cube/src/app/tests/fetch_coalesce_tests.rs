//! Fetch coalescing against real fetches: the declared `jj` fetching over a
//! local transport from a bare upstream repository into one shared store
//! with several workspaces, all in a temp dir.
//!
//! Each caller fetches from its own workspace and its git subprocesses write
//! a `GIT_TRACE` log of their own, so a test counts the fetches, upload-pack
//! runs and connectivity checks (`git rev-list --objects ... --not --all`)
//! that actually happened. Callers are threads: each opens the coordination
//! files itself, and `flock` locks belong to the open file, so they exclude
//! one another exactly as separate cube processes do (the cross-process
//! protocol has its own multi-process test in `process_single_flight`).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use boss_engine_test_git::jj::JjRepo;
use tempfile::TempDir;

use crate::app::errors::{CubeError, Result};
use crate::app::fetch_coalesce::{coalesced_fetch_with, enabled_by, requested_fetches};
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
        if invocation.program == "jj" {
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
        RealCommandRunner::invocation(&self.workspaces[workspace], "jj", &["git", "fetch"])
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

    let failed_callers = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            let runner = store.runner(Some("caller-0"));
            let fetch = store.fetch_invocation(0);
            coalesced_fetch_with(coalescing, None, &fetch, None, || {
                let out = run_jj_network(&runner, None, &fetch)?;
                assert_eq!(
                    store.remote_main(0),
                    old_head,
                    "the first caller fetched before the upstream moved"
                );
                std::fs::write(&fetched, "").unwrap();
                wait_for("the gate", || gate.exists());
                Ok(out)
            })
        });
        wait_for("the first fetch", || fetched.exists());
        let new_head = store.advance_upstream("second");

        let later: Vec<_> = (1..CALLERS)
            .map(|index| {
                let store = &store;
                scope.spawn(move || {
                    let runner = store.runner(Some(&format!("caller-{index}")));
                    let fetch = store.fetch_invocation(index);
                    coalesced_fetch_with(coalescing, None, &fetch, None, || run_jj_network(&runner, None, &fetch))
                        .map(|()| store.remote_main(index))
                        .map_err(|error| format!("caller {index}: {error}"))
                })
            })
            .collect();
        if coalescing {
            let fetch = store.fetch_invocation(0);
            wait_for("every caller to ask", || requested_fetches(&fetch) == CALLERS as u64);
        }
        std::fs::write(&gate, "").unwrap();

        first.join().unwrap().expect("first caller");
        let mut failed_callers = 0;
        for (index, caller) in later.into_iter().enumerate() {
            match caller.join().unwrap() {
                Ok(head) => assert_eq!(
                    head,
                    new_head,
                    "caller {} asked after the upstream moved, so it must see the new head",
                    index + 1
                ),
                // With coalescing off, concurrent fetches of one store can
                // lose the race for the remote-tracking ref lock.
                Err(error) if !coalescing => {
                    eprintln!("uncoordinated fetch failed: {error}");
                    failed_callers += 1;
                }
                Err(error) => panic!("{error}"),
            }
        }
        failed_callers
    });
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

    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            let runner = store.runner(None);
            let fetch = store.fetch_invocation(0);
            coalesced_fetch_with(true, None, &fetch, None, || {
                let result = run_jj_network(&runner, None, &fetch);
                std::fs::write(&failed, "").unwrap();
                wait_for("the gate", || gate.exists());
                result
            })
        });
        wait_for("the first fetch to fail", || failed.exists());
        std::fs::rename(&away, &store.upstream).unwrap();
        let waiters: Vec<_> = (1..4)
            .map(|index| {
                let store = &store;
                scope.spawn(move || {
                    let runner = store.runner(Some(&format!("waiter-{index}")));
                    let fetch = store.fetch_invocation(index);
                    coalesced_fetch_with(true, None, &fetch, None, || run_jj_network(&runner, None, &fetch))?;
                    Ok::<_, CubeError>(store.remote_main(index))
                })
            })
            .collect();
        wait_for("every caller to ask", || {
            requested_fetches(&store.fetch_invocation(0)) == 4
        });
        std::fs::write(&gate, "").unwrap();

        let error = first.join().unwrap().expect_err("the upstream was missing");
        assert!(matches!(error, CubeError::CommandFailed { .. }), "{error:?}");
        for waiter in waiters {
            assert_eq!(
                waiter.join().unwrap().expect("a waiter never sees the leader's error"),
                head
            );
        }
    });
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

        let by_remote =
            RealCommandRunner::invocation(&busy.workspaces[1], "jj", &["git", "fetch", "--remote", "origin"]);
        coalesced_fetch_with(true, None, &by_remote, deadline(), || {
            run_jj_network(&busy.runner(None), None, &by_remote)
        })
        .expect("a different fetch of the same store does not wait");

        std::fs::write(&gate, "").unwrap();
        leader.join().unwrap().expect("leader");
    });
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
