//! The registration reconcile against a real jj store (the retire-on-removal
//! command sequence is pinned by the remove and reconcile tests).

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::command_runner::{CommandRunner, RealCommandRunner};
use crate::metadata::{RepoRecord, WorkspaceCandidate};
use crate::store::Store;

use crate::app::jj_registrations::reconcile_jj_registrations;

use super::pr_bookmarks_tests::DeclaredJj;
use super::support::{audit_events, with_database_path};

struct Pool {
    dir: TempDir,
    database_path: PathBuf,
    source: PathBuf,
    workspace_root: PathBuf,
    runner: DeclaredJj,
}

impl Pool {
    fn new() -> Self {
        let (dir, database_path) = with_database_path();
        let config = dir.path().join("jj-config.toml");
        std::fs::write(
            &config,
            "[user]\nname = \"Cube Test\"\nemail = \"cube@example.invalid\"\n",
        )
        .unwrap();
        let binary = std::fs::canonicalize(std::env::var("BOSS_JJ_BIN").expect("Bazel must declare the jj binary"))
            .expect("declared jj binary exists");
        let source = dir.path().join("source");
        let workspace_root = dir.path().join("workspaces");
        std::fs::create_dir_all(&workspace_root).unwrap();
        let pool = Self {
            dir,
            database_path,
            source,
            workspace_root,
            runner: DeclaredJj { binary, config },
        };
        pool.jj(
            pool.dir.path(),
            &["git", "init", "--colocate", pool.source.to_str().unwrap()],
        );
        std::fs::write(pool.source.join("a.txt"), "a\n").unwrap();
        pool.jj(&pool.source, &["describe", "-m", "base"]);
        pool.jj(&pool.source, &["bookmark", "create", "main", "-r", "@"]);
        pool.jj(&pool.source, &["new", "main"]);
        pool.store()
            .upsert_repo(&RepoRecord {
                repo: "mono".to_string(),
                origin: "git@github.com:spinyfin/mono.git".to_string(),
                main_branch: "main".to_string(),
                workspace_root: pool.workspace_root.clone(),
                workspace_prefix: "mono-agent-".to_string(),
                source: Some(pool.source.clone()),
                clone_command: None,
            })
            .unwrap();
        pool
    }

    fn store(&self) -> Store {
        Store::open_at(&self.database_path).unwrap()
    }

    fn jj(&self, cwd: &Path, args: &[&str]) -> String {
        self.runner
            .run(&RealCommandRunner::invocation(cwd, "jj", args))
            .unwrap_or_else(|e| panic!("jj {args:?} in {}: {e}", cwd.display()))
    }

    fn add_workspace(&self, path: &Path) {
        let name = path.file_name().unwrap().to_str().unwrap();
        self.jj(
            &self.source,
            &["workspace", "add", path.to_str().unwrap(), "--name", name, "-r", "main"],
        );
    }

    fn registrations(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .jj(&self.source, &["--ignore-working-copy", "workspace", "list"])
            .lines()
            .filter_map(|line| line.split_once(": ").map(|(name, _)| name.to_string()))
            .collect();
        names.sort();
        names
    }
}

#[test]
fn reconcile_salvages_then_forgets_only_registrations_cube_does_not_know() {
    let pool = Pool::new();
    let known = pool.workspace_root.join("mono-agent-001");
    let undiscovered = pool.workspace_root.join("mono-agent-002");
    let stale = pool.workspace_root.join("mono-agent-091");
    let stale_with_work = pool.dir.path().join("board-baseline");
    for path in [&known, &undiscovered, &stale, &stale_with_work] {
        pool.add_workspace(path);
    }
    std::fs::write(stale_with_work.join("work.txt"), "keep me\n").unwrap();
    pool.jj(&stale_with_work, &["describe", "-m", "unpublished work"]);
    std::fs::remove_dir_all(&stale).unwrap();
    std::fs::remove_dir_all(&stale_with_work).unwrap();
    // A registry row is what makes a workspace cube's, directory or not.
    pool.store()
        .sync_workspaces(
            "mono",
            &[WorkspaceCandidate {
                workspace_id: "mono-agent-001".to_string(),
                workspace_path: known.clone(),
            }],
        )
        .unwrap();
    std::fs::remove_dir_all(&known).unwrap();

    let forgotten = reconcile_jj_registrations(&pool.runner, &pool.store(), Some(&pool.database_path), None);

    assert_eq!(forgotten, 2);
    assert_eq!(pool.registrations(), ["default", "mono-agent-001", "mono-agent-002"]);
    let events = audit_events(&pool.dir);
    let salvaged: Vec<(&str, Option<&str>)> = events
        .iter()
        .filter(|event| event["event"] == "workspace.jj_registration_forgotten")
        .map(|event| (event["workspace_id"].as_str().unwrap(), event["salvaged_to"].as_str()))
        .collect();
    let record = salvaged
        .iter()
        .find(|(id, _)| *id == "board-baseline")
        .and_then(|(_, path)| *path)
        .expect("the unpublished work was salvaged");
    let patches: String = std::fs::read_dir(Path::new(record).join("patches"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    assert!(patches.contains("+keep me"), "{patches}");
    assert!(
        salvaged.contains(&("mono-agent-091", None)),
        "nothing to salvage for the empty one: {salvaged:?}"
    );
}
