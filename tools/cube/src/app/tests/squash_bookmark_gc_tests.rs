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
}

impl<'a> SquashRunner<'a> {
    fn new(jj: &'a DeclaredJj) -> Self {
        Self {
            jj,
            prs: HashMap::new(),
            fetches: RefCell::new(0),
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
    assert_eq!(f.bookmark_commits("boss/exec_held"), [sha]);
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
