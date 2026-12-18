//! Real-jj coverage: the jj is the one Bazel declares in `BOSS_JJ_BIN`, 0.26
//! (recreate path) in the main target and 0.46 (`jj metaedit`) in its twin.

use std::path::PathBuf;

use boss_engine_test_git::jj::JjRepo;

use super::*;

struct Workspace {
    _root: tempfile::TempDir,
    path: PathBuf,
}

#[async_trait]
impl Runner for Workspace {
    async fn run(&self, args: &[&str]) -> Result<String, String> {
        Ok(JjRepo::run(&self.path, args))
    }
}

impl Workspace {
    /// A worker workspace on `main` whose files all read `base\n`.
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let path = JjRepo::new(root.path()).worker;
        let workspace = Self { _root: root, path };
        workspace.write(&[("a.txt", "base\n"), ("b.txt", "base\n")]);
        workspace.jj(&["commit", "-m", "seed"]);
        workspace.jj(&["bookmark", "set", "main", "-r", "@-"]);
        workspace
    }

    fn jj(&self, args: &[&str]) -> String {
        JjRepo::run(&self.path, args)
    }

    fn write(&self, files: &[(&str, &str)]) {
        for (path, content) in files {
            std::fs::write(self.path.join(path), content).unwrap();
        }
    }

    fn at(&self, revision: &str, template: &str) -> String {
        self.jj(&["log", "-r", revision, "--no-graph", "-T", template])
            .trim()
            .to_owned()
    }

    fn commits_of(&self, change: &str) -> Vec<String> {
        self.jj(&[
            "log",
            "-r",
            &format!("present({change})"),
            "--no-graph",
            "-T",
            "commit_id ++ \"\\n\"",
        ])
        .lines()
        .map(str::to_owned)
        .collect()
    }

    fn file_at(&self, revision: &str, path: &str) -> String {
        self.jj(&["file", "show", "-r", revision, path])
    }

    /// Run 1 of an interrupted chore: commit X is pushed (`published`), then
    /// the working copy keeps amending it into X'. Both stay visible, as a
    /// remote bookmark keeps X visible. Returns (change, X, X').
    fn pushed_then_amended(&self, amend: impl FnOnce(&Self)) -> (String, String, String) {
        self.write(&[("a.txt", "pushed\n")]);
        self.jj(&["describe", "-m", "feature"]);
        self.jj(&["bookmark", "set", "published", "-r", "@"]);
        let change = self.at("@", "change_id");
        let pushed = self.at("@", "commit_id");
        amend(self);
        self.jj(&["debug", "snapshot"]);
        let amended = self.at("@", "commit_id");
        assert_ne!(pushed, amended);
        // A remote bookmark stays on what was pushed; the local one followed
        // the amendment, so put it back.
        self.jj(&["bookmark", "set", "published", "-r", &pushed, "--allow-backwards"]);
        (change, pushed, amended)
    }

    /// Run 2 restaged X' onto the pushed X: a child with the same change id.
    /// That is what jj 0.26 does. Later jj abandons an identical copy while
    /// rebasing unless asked not to, so ask, to reach the same state.
    fn restaged_onto_pushed(&self, pushed: &str) {
        let mut args = vec!["rebase", "-r", "@", "-d", pushed];
        if self.jj(&["rebase", "--help"]).contains("--keep-divergent") {
            args.push("--keep-divergent");
        }
        self.jj(&args);
    }
}

#[tokio::test]
async fn differing_copy_keeps_both_patches_under_a_fresh_change_id() {
    let repo = Workspace::new();
    let (change, pushed, _) = repo.pushed_then_amended(|repo| repo.write(&[("b.txt", "amended\n")]));
    repo.restaged_onto_pushed(&pushed);
    assert_eq!(repo.commits_of(&change).len(), 2, "fixture must be divergent");

    let repairs = repair_divergence(&repo, "main..@", "::@", "::published").await.unwrap();

    let [repair] = repairs.as_slice() else {
        panic!("expected one repair, got {repairs:?}");
    };
    assert_eq!(repair.change_id, change);
    assert_eq!(repair.kept_commit, pushed);
    let Action::Reidentified {
        new_change_id, method, ..
    } = &repair.action
    else {
        panic!("expected a fresh change id, got {repair:?}");
    };
    let expected = if jj_compat::detected_version(&JjRepo::binary()).unwrap().0 >= METAEDIT_MINOR {
        Method::Metaedit
    } else {
        Method::Recreate
    };
    assert_eq!(*method, expected);
    assert_eq!(repo.commits_of(&change), std::slice::from_ref(&pushed));
    assert_eq!(repo.at("@", "change_id"), *new_change_id);
    assert_eq!(repo.at("@", "description.first_line()"), "feature");
    assert_eq!(repo.at("@-", "commit_id"), pushed);
    // Both patches survive: X's edit to a.txt below, the amendment above.
    assert_eq!(repo.file_at("@", "a.txt"), "pushed\n");
    assert_eq!(repo.file_at("@", "b.txt"), "amended\n");
    assert_eq!(repo.file_at(&pushed, "b.txt"), "base\n");
    assert_eq!(repo.at("@", "divergent"), "false");
}

#[tokio::test]
async fn identical_copy_is_abandoned() {
    let repo = Workspace::new();
    let (change, pushed, _) = repo.pushed_then_amended(|repo| {
        repo.jj(&["describe", "-m", "feature, reworded"]);
    });
    repo.restaged_onto_pushed(&pushed);
    assert_eq!(repo.commits_of(&change).len(), 2, "fixture must be divergent");

    let repairs = repair_divergence(&repo, "main..@", "::@", "::published").await.unwrap();

    let [repair] = repairs.as_slice() else {
        panic!("expected one repair, got {repairs:?}");
    };
    assert!(matches!(repair.action, Action::AbandonedIdentical { .. }), "{repair:?}");
    assert!(
        repair
            .to_string()
            .contains("its description differed and was discarded"),
        "{repair}"
    );
    assert_eq!(repo.commits_of(&change), std::slice::from_ref(&pushed));
    assert_eq!(repo.at("@-", "commit_id"), pushed);
    assert_eq!(repo.at("@", "empty"), "true");
}

#[tokio::test]
async fn divergence_outside_the_ancestry_is_left_alone() {
    let repo = Workspace::new();
    let (change, pushed, amended) = repo.pushed_then_amended(|repo| repo.write(&[("b.txt", "amended\n")]));
    // The pushed copy is visible, but on another branch.
    repo.jj(&["new", &pushed, "-m", "elsewhere"]);
    repo.jj(&["edit", &amended]);

    let repairs = repair_divergence(&repo, "main..@", "::@", "::published").await.unwrap();

    assert!(repairs.is_empty(), "{repairs:?}");
    assert_eq!(repo.commits_of(&change).len(), 2);
}

#[tokio::test]
async fn amendment_of_a_pushed_commit_is_restaged_as_its_successor() {
    let repo = Workspace::new();
    let (change, pushed, amended) = repo.pushed_then_amended(|repo| repo.write(&[("a.txt", "amended\n")]));
    repo.jj(&["bookmark", "set", "preserved", "-r", &amended]);
    repo.jj(&["new", &pushed]);

    let sources = |tip: &str| format!("(::{tip} ~ ::published) ~ empty()");
    let (repairs, tip) = split_from_published(&repo, &amended, &sources, "::published", "::published")
        .await
        .unwrap();

    let [repair] = repairs.as_slice() else {
        panic!("expected one repair, got {repairs:?}");
    };
    let Action::Successor { new_change_id, .. } = &repair.action else {
        panic!("expected a successor, got {repair:?}");
    };
    assert_eq!(repo.commits_of(&change), std::slice::from_ref(&pushed));
    assert_eq!(repo.at(&tip, "change_id"), *new_change_id);
    assert_eq!(repo.at(&format!("{tip}-"), "commit_id"), pushed);
    assert_eq!(repo.at("preserved", "commit_id"), tip);
    assert_eq!(repo.file_at(&tip, "a.txt"), "amended\n");
    // The successor's patch is the amendment alone: no conflict, no replay.
    assert_eq!(repo.at(&tip, "conflict"), "false");
    assert_eq!(repo.jj(&["diff", "-r", &tip, "--summary"]).trim(), "M a.txt");
}

#[tokio::test]
async fn unchanged_copy_of_a_pushed_commit_collapses_onto_it() {
    let repo = Workspace::new();
    let (change, pushed, amended) = repo.pushed_then_amended(|repo| {
        repo.jj(&["describe", "-m", "feature, reworded"]);
    });
    repo.jj(&["new", &pushed]);

    let sources = |tip: &str| format!("::{tip} ~ ::published");
    let (repairs, tip) = split_from_published(&repo, &amended, &sources, "::published", "::published")
        .await
        .unwrap();

    assert!(
        matches!(
            repairs.as_slice(),
            [Repair {
                action: Action::AbandonedIdentical { .. },
                ..
            }]
        ),
        "{repairs:?}"
    );
    assert_eq!(tip, pushed);
    assert_eq!(repo.commits_of(&change), [pushed]);
}

/// Fails the first command that starts with `verb`.
struct FailingAt<'a> {
    repo: &'a Workspace,
    verb: &'static str,
}

#[async_trait]
impl Runner for FailingAt<'_> {
    async fn run(&self, args: &[&str]) -> Result<String, String> {
        if args.first() == Some(&self.verb) {
            return Err(format!("{} refused", self.verb));
        }
        self.repo.run(args).await
    }
}

#[tokio::test]
async fn a_repair_that_fails_partway_reports_that_it_changed_the_repository() {
    let repo = Workspace::new();
    let (change, pushed, _) = repo.pushed_then_amended(|repo| {
        repo.jj(&["describe", "-m", "feature, reworded"]);
    });
    repo.restaged_onto_pushed(&pushed);
    let runner = FailingAt {
        repo: &repo,
        verb: "abandon",
    };

    let failure = repair_divergence(&runner, "main..@", "::@", "::published")
        .await
        .unwrap_err();

    assert!(failure.changed_repository());
    assert_eq!(failure.in_progress.as_ref().map(|(id, _)| id), Some(&change));
    assert!(failure.to_string().contains("abandon refused"), "{failure}");
    assert!(failure.to_string().contains("stopped partway"), "{failure}");
}

#[tokio::test]
async fn a_repair_that_fails_before_rewriting_reports_an_unchanged_repository() {
    let repo = Workspace::new();
    let runner = FailingAt {
        repo: &repo,
        verb: "log",
    };

    let failure = repair_divergence(&runner, "main..@", "::@", "::published")
        .await
        .unwrap_err();

    assert!(!failure.changed_repository(), "{failure}");
}

#[tokio::test]
async fn identical_patch_after_a_revert_is_retained() {
    let repo = Workspace::new();
    let (change, pushed, amended) = repo.pushed_then_amended(|repo| {
        repo.jj(&["describe", "-m", "reapply feature"]);
    });
    repo.jj(&["new", &pushed, "-m", "revert feature"]);
    repo.write(&[("a.txt", "base\n")]);
    let reverted = repo.at("@", "commit_id");
    repo.jj(&["edit", &amended]);
    repo.restaged_onto_pushed(&reverted);
    assert_eq!(repo.commits_of(&change).len(), 2);
    assert!(
        same_patch(&repo, version(&repo).await.unwrap(), &pushed, "@")
            .await
            .unwrap()
    );
    let before_tree = repo.at("@", "tree_id");

    let repairs = repair_divergence(&repo, "main..@", "::@", "::published").await.unwrap();

    assert!(matches!(
        repairs.as_slice(),
        [Repair {
            action: Action::Reidentified { .. },
            ..
        }]
    ));
    assert_eq!(repo.at("@", "tree_id"), before_tree);
    assert_eq!(repo.at("@-", "commit_id"), reverted);
    assert_eq!(repo.file_at("@-", "a.txt"), "base\n");
    assert_eq!(repo.file_at("@", "a.txt"), "pushed\n");
    assert_eq!(repo.at("@", "description.first_line()"), "reapply feature");
    assert_eq!(repo.commits_of(&change), [pushed]);
    assert_eq!(repo.at("@", "divergent"), "false");
}
