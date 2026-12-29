use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;

use tempfile::TempDir;

use crate::fake_runner::FakeRunner;
use crate::notes::{
    NotesRequest, WHATS_NEW_LIMIT, ensure_full_history_for_test, generate_notes, repo_slug_from_origin_for_test,
    truncate_whats_new,
};

const TRUNCATION_SUFFIX: &str = "\n…";

fn git(dir: &Path, args: &[&str]) {
    let output = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn init_repo() -> TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    git(dir.path(), &["init"]);
    git(dir.path(), &["symbolic-ref", "HEAD", "refs/heads/main"]);
    git(dir.path(), &["config", "user.email", "dev@example.com"]);
    git(dir.path(), &["config", "user.name", "Dev"]);
    fs::write(dir.path().join("ios.txt"), "one\n").expect("write");
    git(dir.path(), &["add", "ios.txt"]);
    git(dir.path(), &["commit", "-m", "Initial commit"]);
    git(dir.path(), &["tag", "base"]);
    fs::write(dir.path().join("ios.txt"), "two\n").expect("write");
    git(dir.path(), &["add", "ios.txt"]);
    git(dir.path(), &["commit", "-m", "Improve iOS sign-in (#42)"]);
    dir
}

#[test]
fn generates_plain_scoped_notes_after_unshallowing() {
    let repo = init_repo();
    let runner = FakeRunner::default().shallow();
    let notes = generate_notes(
        &runner,
        NotesRequest {
            git_dir: repo.path(),
            from: "base",
            to: "HEAD",
            paths: &["ios.txt".to_owned()],
            github_repo: Some("example/app"),
            empty_text: "No iOS-specific changes in this build.",
        },
    )
    .expect("notes generate");
    assert_eq!(notes, "Improve iOS sign-in");
    assert!(
        runner.has_call_containing("fetch --unshallow origin"),
        "calls={:?}",
        runner.calls.borrow()
    );
}

#[test]
fn uses_deliberate_empty_message_when_no_path_entries_exist() {
    let repo = init_repo();
    let runner = FakeRunner::default();
    let notes = generate_notes(
        &runner,
        NotesRequest {
            git_dir: repo.path(),
            from: "base",
            to: "HEAD",
            paths: &["android/**".to_owned()],
            github_repo: Some("example/app"),
            empty_text: "No iOS-specific changes in this build.",
        },
    )
    .expect("notes generate");
    assert_eq!(notes, "No iOS-specific changes in this build.");
}

#[test]
fn truncation_preserves_utf8_and_stays_within_the_conservative_bound() {
    let notes = "é".repeat(WHATS_NEW_LIMIT + 10);
    let truncated = truncate_whats_new(&notes);
    assert!(truncated.ends_with(TRUNCATION_SUFFIX));
    assert_eq!(truncated.chars().count(), WHATS_NEW_LIMIT);
}

#[test]
fn unshallows_a_shallow_checkout_and_skips_fetch_otherwise() {
    let repo = init_repo();
    let shallow = FakeRunner::default().shallow();
    ensure_full_history_for_test(&shallow, repo.path()).expect("unshallow");
    assert!(shallow.has_call_containing("fetch --unshallow origin"));

    let full = FakeRunner::default();
    ensure_full_history_for_test(&full, repo.path()).expect("already full");
    assert!(!full.has_call_containing("fetch --unshallow"));
}

#[test]
fn derives_the_github_repo_from_origin() {
    let repo = init_repo();
    let runner = FakeRunner::default().origin("https://github.com/acme/widgets.git");
    let slug = repo_slug_from_origin_for_test(&runner, repo.path()).expect("slug");
    assert_eq!(slug, "acme/widgets");
}

#[test]
fn a_real_change_named_no_changes_is_not_replaced_by_empty_text() {
    let repo = init_repo();
    fs::write(repo.path().join("ios.txt"), "three\n").unwrap();
    git(repo.path(), &["add", "ios.txt"]);
    git(repo.path(), &["commit", "-m", "No changes. (#43)"]);
    let notes = generate_notes(
        &FakeRunner::default(),
        NotesRequest {
            git_dir: repo.path(),
            from: "HEAD~1",
            to: "HEAD",
            paths: &["ios.txt".to_owned()],
            github_repo: Some("example/app"),
            empty_text: "Empty range",
        },
    )
    .unwrap();
    assert_eq!(notes, "No changes.");
}
