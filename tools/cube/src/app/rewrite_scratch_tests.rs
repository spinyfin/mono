use std::path::PathBuf;

use super::*;

struct Fixture {
    dir: tempfile::TempDir,
    scratch: PathBuf,
    linked: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let linked = dir.path().join("source/.jj/repo/store");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join("object"), "kept").unwrap();
        let scratch = dir.path().join("source/.jj").join(format!("{PREFIX}abc"));
        std::fs::create_dir_all(scratch.join(".jj/repo")).unwrap();
        std::os::unix::fs::symlink(&linked, scratch.join(".jj/repo/store")).unwrap();
        Self { dir, scratch, linked }
    }

    fn database(&self) -> PathBuf {
        self.dir.path().join("state.db")
    }

    /// Run the sweep as if `later` had passed since the directory was made.
    fn sweep(&self, later: Duration) {
        remove_abandoned(
            "mono",
            &self.dir.path().join("source"),
            Some(&self.database()),
            SystemTime::now() + later,
        );
    }
}

#[test]
fn an_old_unowned_directory_is_removed_without_touching_link_targets() {
    let fixture = Fixture::new();
    fixture.sweep(MIN_AGE);
    assert!(!fixture.scratch.exists());
    assert_eq!(std::fs::read_to_string(fixture.linked.join("object")).unwrap(), "kept");
}

#[test]
fn a_recent_directory_is_kept() {
    let fixture = Fixture::new();
    fixture.sweep(Duration::from_secs(60));
    assert!(fixture.scratch.exists());
}

#[test]
fn a_directory_is_kept_while_a_rewrite_holds_the_store_gc_lock() {
    let fixture = Fixture::new();
    let lock = store_gc_lock_path("mono", Some(&fixture.database())).unwrap();
    let held = RepoLock::try_acquire(&lock).unwrap().unwrap();
    fixture.sweep(MIN_AGE);
    assert!(fixture.scratch.exists());
    drop(held);
    fixture.sweep(MIN_AGE);
    assert!(!fixture.scratch.exists());
}

#[test]
fn a_directory_recording_unpublished_heads_is_left_for_the_upkeep_pass_that_sweeps_it() {
    let fixture = Fixture::new();
    std::fs::write(fixture.scratch.join(PRODUCED_HEADS), "abc\n").unwrap();
    {
        let _converging = crate::app::store_gc_quiet::ConvergeInTest::set(true);
        fixture.sweep(MIN_AGE);
        assert!(
            fixture.scratch.exists(),
            "its record names operation files still in the store"
        );
    }
    // With that pass switched off nothing else would ever remove it.
    let _host_quiet = crate::app::store_gc_quiet::ConvergeInTest::set(false);
    fixture.sweep(MIN_AGE);
    assert!(!fixture.scratch.exists());
}
