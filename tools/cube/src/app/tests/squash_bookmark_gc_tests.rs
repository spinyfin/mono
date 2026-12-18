//! The squash-merge half of the bookmark sweep, against real jj with only
//! GitHub and the remote's URL simulated.

use std::cell::RefCell;
use std::collections::HashMap;

use clap::Parser;

use super::*;

/// Reports a github.com remote, answers PR lookups from `prs` (branch to JSON
/// array) and counts fetches instead of running them.
struct SquashRunner<'a> {
    jj: &'a DeclaredJj,
    prs: HashMap<String, String>,
    fetches: RefCell<usize>,
    lookups: RefCell<Vec<String>>,
    fail_branch: Option<String>,
}

impl<'a> SquashRunner<'a> {
    fn new(jj: &'a DeclaredJj) -> Self {
        Self {
            jj,
            prs: HashMap::new(),
            fetches: RefCell::new(0),
            lookups: RefCell::new(Vec::new()),
            fail_branch: None,
        }
    }

    fn pr(mut self, branch: &str, state: &str, head: &str) -> Self {
        self.prs.insert(
            branch.to_string(),
            format!(r#"[{{"state":"{state}","head":{{"sha":"{head}"}}}}]"#),
        );
        self
    }
}

impl CommandRunner for SquashRunner<'_> {
    fn run(&self, invocation: &CommandInvocation) -> Result<String> {
        if invocation.program == "gh" {
            let branch = invocation.args[1]
                .split_once("head=example:")
                .and_then(|(_, rest)| rest.strip_suffix("&state=all"))
                .expect("a by-branch PR lookup");
            self.lookups.borrow_mut().push(branch.to_string());
            if self.fail_branch.as_deref() == Some(branch) {
                return Err(CubeError::InvalidArgument("GitHub unavailable".to_string()));
            }
            return Ok(self.prs.get(branch).cloned().unwrap_or_else(|| "[]".to_string()));
        }
        if invocation.args == ["git", "remote", "list"] {
            return Ok("origin https://github.com/example/repo".to_string());
        }
        if invocation.args == ["git", "fetch"] {
            *self.fetches.borrow_mut() += 1;
            return Ok(String::new());
        }
        self.jj.run(invocation)
    }
}

/// A bookmarked non-empty commit off `main` that no remote holds, as a squash
/// merge followed by branch deletion leaves it.
fn exec_branch(f: &Fixture, name: &str) -> String {
    f.jj(&f.ws, &["new", "main", "-m", name]);
    std::fs::write(f.ws.join(format!("{}.txt", name.replace('/', "_"))), "work\n").unwrap();
    f.jj(&f.ws, &["bookmark", "create", name, "-r", "@"]);
    let sha = f.commit("@");
    f.jj(&f.ws, &["new", "main"]);
    sha
}

fn sweep(f: &Fixture, runner: &SquashRunner<'_>) -> Vec<String> {
    let (_dir, db) = super::super::support::with_database_path();
    crate::app::gc::gc_workspace_bookmarks(runner, Some(&db), &f.ws, false, false).unwrap()
}

#[test]
fn forgets_squash_merged_and_closed_branches_and_keeps_the_rest() {
    let f = Fixture::new();
    let merged = exec_branch(&f, "boss/exec_merged");
    let open = exec_branch(&f, "boss/exec_open");
    exec_branch(&f, "boss/exec_no_pr");
    let ahead = exec_branch(&f, "boss/exec_ahead");
    // A commit added after the PR's head was pushed.
    f.jj(&f.ws, &["new", &ahead, "-m", "unpushed"]);
    std::fs::write(f.ws.join("more.txt"), "more\n").unwrap();
    f.jj(&f.ws, &["bookmark", "set", "boss/exec_ahead", "-r", "@"]);
    f.jj(&f.ws, &["new", "main"]);
    let runner = SquashRunner::new(&f.runner)
        .pr("boss/exec_merged", "closed", &merged)
        .pr("boss/exec_open", "open", &open)
        .pr("boss/exec_ahead", "closed", &ahead);

    assert_eq!(sweep(&f, &runner), ["boss/exec_merged"]);
    assert!(f.bookmark_commits("boss/exec_merged").is_empty());
    for kept in ["boss/exec_open", "boss/exec_no_pr", "boss/exec_ahead"] {
        assert_eq!(f.bookmark_commits(kept).len(), 1, "{kept}");
    }
}

#[test]
fn keeps_a_merged_branch_that_another_working_copy_is_on() {
    let f = Fixture::new();
    let sha = exec_branch(&f, "boss/exec_held");
    // The root stands in for a leased sibling working on top of the branch.
    f.jj(&f.root, &["new", "boss/exec_held"]);
    let runner = SquashRunner::new(&f.runner).pr("boss/exec_held", "closed", &sha);

    assert!(sweep(&f, &runner).is_empty());
    assert!(runner.lookups.borrow().is_empty());
    assert_eq!(f.bookmark_commits("boss/exec_held"), [sha]);
}

#[test]
fn automatic_pool_sweep_fetches_once_for_workspaces_sharing_a_store() {
    let l = LeaseEntry::new();
    let runner = SquashRunner::new(&l.f.runner);
    let mut store = crate::store::Store::open_at(&l.db).unwrap();
    let candidates: Vec<_> = [&l.f.ws, &l.sibling]
        .into_iter()
        .map(|path| crate::metadata::WorkspaceCandidate {
            workspace_id: path.file_name().unwrap().to_string_lossy().into_owned(),
            workspace_path: path.clone(),
        })
        .collect();
    store.sync_workspaces("mono", &candidates).unwrap();
    store
        .set_pool_metadata_i(crate::app::gc::POOL_GC_LAST_AT_KEY, 0)
        .unwrap();
    crate::app::gc::maybe_trigger_pool_gc(
        &runner,
        &super::super::support::no_processes(),
        &mut store,
        Some(&l.db),
        crate::app::util::current_epoch_s().unwrap(),
    )
    .unwrap();
    assert_eq!(*runner.fetches.borrow(), 1);
}

#[test]
fn keeps_a_branch_still_present_on_a_remote() {
    let f = Fixture::new();
    let sha = exec_branch(&f, "boss/exec_remote");
    // Create a real remote-tracking bookmark through the fixture's git repo.
    f.jj(&f.ws, &["git", "export"]);
    f.jj(&f.ws, &["git", "remote", "add", "origin", f.root.to_str().unwrap()]);
    f.jj(&f.ws, &["git", "fetch", "--remote", "origin"]);
    assert!(
        !f.jj(&f.ws, &["log", "-r", "boss/exec_remote@origin", "--no-graph"])
            .is_empty()
    );
    let runner = SquashRunner::new(&f.runner).pr("boss/exec_remote", "closed", &sha);
    assert!(sweep(&f, &runner).is_empty());
    assert!(runner.lookups.borrow().is_empty());
    assert_eq!(f.bookmark_commits("boss/exec_remote"), [sha]);
}

fn allow_next_round(f: &Fixture, db: &Path) {
    let key = format!(
        "squash_bookmark_gc_last_lookup:{}",
        crate::lock::workspace_repo_dir(&f.ws).unwrap().display()
    );
    crate::store::Store::open_at(db)
        .unwrap()
        .set_pool_metadata_i(&key, 0)
        .unwrap();
}

#[test]
fn caps_lookups_throttles_rounds_and_resumes_past_kept_and_forgotten_names() {
    let f = Fixture::new();
    let mut runner = SquashRunner::new(&f.runner);
    let cap = crate::app::squash_bookmark_gc::MAX_LOOKUPS_PER_SWEEP;
    for i in 0..cap + 5 {
        let name = format!("boss/exec_{i:03}");
        let sha = exec_branch(&f, &name);
        if i % 2 == 0 {
            runner = runner.pr(&name, "closed", &sha);
        }
    }
    let (_dir, db) = super::super::support::with_database_path();
    let run = || crate::app::gc::gc_workspace_bookmarks(&runner, Some(&db), &f.ws, false, false).unwrap();
    assert_eq!(run().len(), cap / 2);
    assert_eq!(runner.lookups.borrow().len(), cap);
    assert!(run().is_empty());
    assert_eq!(
        runner.lookups.borrow().len(),
        cap,
        "immediate release must not spend more quota"
    );
    allow_next_round(&f, &db);
    assert_eq!(run().len(), 3);
    assert_eq!(
        &runner.lookups.borrow()[cap..cap + 5],
        &[
            "boss/exec_030",
            "boss/exec_031",
            "boss/exec_032",
            "boss/exec_033",
            "boss/exec_034",
        ]
    );
}

#[test]
fn lookup_failure_audits_completed_deletions_and_throttles_retry() {
    let f = Fixture::new();
    f.jj(&f.ws, &["bookmark", "create", "boss/exec_in_main", "-r", "main"]);
    let sha = exec_branch(&f, "boss/exec_a");
    exec_branch(&f, "boss/exec_b");
    let mut runner = SquashRunner::new(&f.runner).pr("boss/exec_a", "closed", &sha);
    runner.fail_branch = Some("boss/exec_b".to_string());
    let (_dir, db) = super::super::support::with_database_path();
    let run = || crate::app::gc::gc_workspace_bookmarks(&runner, Some(&db), &f.ws, false, false);
    assert!(run().unwrap_err().to_string().contains("GitHub unavailable"));
    assert!(f.bookmark_commits("boss/exec_in_main").is_empty());
    assert!(f.bookmark_commits("boss/exec_a").is_empty());
    assert!(!f.bookmark_commits("boss/exec_b").is_empty());
    assert!(run().unwrap().is_empty());
    assert_eq!(runner.lookups.borrow().len(), 2);
    let events = super::super::support::audit_events(&_dir);
    for (event, name) in [
        ("workspace.merged_bookmarks_forgotten", "boss/exec_in_main"),
        ("workspace.squash_bookmarks_forgotten", "boss/exec_a"),
    ] {
        assert!(
            events.iter().any(|e| e["event"] == event && e["bookmarks"] == name),
            "{events:?}"
        );
    }
}

#[cfg(unix)]
#[test]
fn config_and_environment_off_switches_skip_github_and_keep_bookmarks() {
    use std::os::unix::fs::PermissionsExt;
    let l = LeaseEntry::new();
    let sha = exec_branch(&l.f, "boss/exec_disabled");
    let mut store = crate::store::Store::open_at(&l.db).unwrap();
    store
        .sync_workspaces(
            "mono",
            &[crate::metadata::WorkspaceCandidate {
                workspace_id: "mono-agent-001".to_string(),
                workspace_path: l.f.ws.clone(),
            }],
        )
        .unwrap();
    drop(store);
    let bin = l.f._dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let marker = bin.join("gh-called");
    // All jj operations are real except the network and reported remote URL.
    std::fs::write(bin.join("jj"), format!(
        "#!/bin/sh\nif [ \"$1 $2 $3\" = 'git remote list' ]; then echo 'origin https://github.com/example/repo'; exit 0; fi\nif [ \"$1 $2\" = 'git fetch' ]; then exit 0; fi\nexec '{}' \"$@\"\n", l.f.runner.binary.display(),
    )).unwrap();
    std::fs::write(
        bin.join("gh"),
        format!("#!/bin/sh\ntouch '{}'\necho '[]'\n", marker.display()),
    )
    .unwrap();
    for name in ["jj", "gh"] {
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap_or_default());
    for (configured, override_value) in [(false, None), (true, Some("0")), (false, Some("1"))] {
        std::fs::write(
            bin.join("cube.toml"),
            format!("[bookmark-gc]\nsweep-squash-merged = {configured}\n"),
        )
        .unwrap();
        let mut command =
            std::process::Command::new(std::fs::canonicalize(std::env::var("CUBE_TEST_BIN").unwrap()).unwrap());
        command
            .args(["workspace", "gc"])
            .env("PATH", &path)
            .env("JJ_CONFIG", &l.f.runner.config)
            .env("CUBE_DATA_DIR", l.db.parent().unwrap())
            .env("CUBE_CONFIG_DIR", &bin)
            .env_remove("CUBE_SWEEP_SQUASH_MERGED_BOOKMARKS");
        if let Some(value) = override_value {
            command.env("CUBE_SWEEP_SQUASH_MERGED_BOOKMARKS", value);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(marker.exists(), override_value == Some("1"));
        assert_eq!(l.f.bookmark_commits("boss/exec_disabled"), std::slice::from_ref(&sha));
    }
}

#[test]
fn operator_sweep_fetches_once_for_workspaces_sharing_a_store() {
    let l = LeaseEntry::new();
    let runner = SquashRunner::new(&l.f.runner);
    let mut store = crate::store::Store::open_at(&l.db).unwrap();
    let candidates: Vec<_> = [&l.f.ws, &l.sibling]
        .into_iter()
        .map(|path| crate::metadata::WorkspaceCandidate {
            workspace_id: path.file_name().unwrap().to_string_lossy().into_owned(),
            workspace_path: path.clone(),
        })
        .collect();
    store.sync_workspaces("mono", &candidates).unwrap();
    drop(store);

    crate::app::dispatch::run_with_dependencies(
        crate::cli::Cli::parse_from(["cube", "workspace", "gc"]),
        Some(&l.db),
        &runner,
    )
    .unwrap();

    assert_eq!(*runner.fetches.borrow(), 1);
}
