//! Stock-jj compatibility and cube recovery, run by both jj test twins.
use super::*;
use std::collections::BTreeMap;
use std::fs::{self, File, FileTimes};
use std::process::{Command, Output};
use std::time::SystemTime;

const LOG: &[&str] = &[
    "--ignore-working-copy",
    "log",
    "--no-graph",
    "-r",
    "all()",
    "-T",
    "commit_id",
];

fn stock_log(f: &Fixture) -> Output {
    Command::new(&f.runner.binary)
        .args(LOG)
        .current_dir(&f.root)
        .env("JJ_CONFIG", &f.runner.config)
        .output()
        .unwrap()
}

fn links(f: &Fixture) -> PathBuf {
    let index = f.root.join(".jj/repo/index");
    if index.join("op_links").is_dir() {
        index.join("op_links")
    } else {
        index.join("operations")
    }
}

fn segment(f: &Fixture, op: &str) -> PathBuf {
    let links = links(f);
    let data = fs::read(links.join(op)).unwrap();
    let name = if links.ends_with("operations") {
        String::from_utf8(data).unwrap()
    } else {
        assert_eq!(&data[..2], &[10, 64]);
        data[2..66].iter().map(|byte| format!("{byte:02x}")).collect()
    };
    f.root.join(".jj/repo/index/segments").join(name)
}

fn quarantine(f: &Fixture, path: &Path) -> PathBuf {
    let dir = f.root.join(".jj/repo").join(cube_index_gc::QUARANTINE).join("segments");
    fs::create_dir_all(&dir).unwrap();
    let saved = dir.join(path.file_name().unwrap());
    fs::rename(path, &saved).unwrap();
    saved
}

/// Byte-for-byte repository and working-copy state, excluding only the index
/// cache and cube's quarantine. Includes Git objects/refs, operation heads,
/// operations, views, jj working-copy state, and checked-out files in both WCs.
fn snapshot(f: &Fixture) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(path: &Path, base: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(path).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(base).unwrap();
            if relative == Path::new("root/.jj/repo/index")
                || relative == Path::new("root/.jj/repo/cube-index-quarantine")
            {
                continue;
            }
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&path, base, files);
            } else if kind.is_symlink() {
                files.insert(
                    relative.to_path_buf(),
                    fs::read_link(path).unwrap().as_os_str().as_encoded_bytes().to_vec(),
                );
            } else {
                files.insert(relative.to_path_buf(), fs::read(path).unwrap());
            }
        }
    }
    let mut files = BTreeMap::new();
    walk(f._dir.path(), f._dir.path(), &mut files);
    files
}

#[test]
fn quarantined_ancestor_segment_can_fail_a_stock_jj_command() {
    let f = Fixture::new();
    let before = stock_log(&f);
    assert!(before.status.success());
    let parent = head_id(&f).trim().to_owned();
    let path = segment(&f, &parent);
    f.jj(
        &f.root,
        &["--ignore-working-copy", "bookmark", "create", "new-link", "-r", "feat"],
    );
    let child = head_id(&f).trim().to_owned();
    assert_ne!(parent, child);
    // The current operation has no association, but its indexed ancestor does.
    fs::remove_file(links(&f).join(child)).unwrap();
    let original = fs::read(&path).unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(FileTimes::new().set_modified(SystemTime::now() - cube_index_gc::GRACE * 2))
        .unwrap();
    // Force exactly the accepted ordering, without sleeps: old metadata read,
    // jj-style atomic rewrite, collector move, reader, immediate put-back.
    assert!(fs::metadata(&path).unwrap().modified().unwrap() < SystemTime::now() - cube_index_gc::GRACE);
    let replacement = path.with_extension("replacement");
    fs::write(&replacement, original).unwrap();
    fs::rename(replacement, &path).unwrap();
    let saved = quarantine(&f, &path);
    let state = snapshot(&f);
    let output = stock_log(&f);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(255), "{stderr}");
    assert!(stderr.contains("No such file or directory"), "{stderr}");
    assert!(!stderr.contains("Reindexing"), "{stderr}");
    assert_eq!(
        snapshot(&f),
        state,
        "failed read must change no repository or working-copy data"
    );
    assert!(fs::metadata(&saved).unwrap().modified().unwrap() > SystemTime::now() - cube_index_gc::GRACE);
    let recovery = cube_index_gc::recover(&f.root.join(".jj/repo"));
    assert!(recovery.errors.is_empty(), "{recovery:?}");
    // Only the segment is restored. In particular, do not repair the missing
    // current-operation link: the exact same command must succeed unaided.
    let after = stock_log(&f);
    assert!(after.status.success(), "{}", String::from_utf8_lossy(&after.stderr));
    assert_eq!(after.stdout, before.stdout);
    assert!(!String::from_utf8_lossy(&after.stderr).contains("Reindexing"));
    assert_eq!(snapshot(&f), state);
}

#[test]
fn index_cleanup_preserves_stock_jj_output_without_reindexing() {
    let f = Fixture::new();
    let before = stock_log(&f);
    assert!(before.status.success());
    let op = head_id(&f).trim().to_owned();
    let live = segment(&f, &op);
    let orphan_name = "f".repeat(128);
    let orphan = live.parent().unwrap().join(&orphan_name);
    fs::copy(&live, &orphan).unwrap();
    let stale_link = links(&f).join(&orphan_name);
    let link = if links(&f).ends_with("operations") {
        orphan_name.into_bytes()
    } else {
        let mut bytes = vec![10, 64];
        bytes.extend([255; 64]);
        bytes
    };
    fs::write(&stale_link, link).unwrap();
    // Removing an old segment that no command rewrites must not produce even
    // the accepted temporary error. Exercise the reader while it is absent.
    let saved = quarantine(&f, &orphan);
    let during = stock_log(&f);
    assert!(during.status.success(), "{}", String::from_utf8_lossy(&during.stderr));
    assert_eq!(during.stdout, before.stdout);
    assert!(!String::from_utf8_lossy(&during.stderr).contains("Reindexing"));
    fs::rename(saved, &orphan).unwrap();
    for directory in [links(&f), live.parent().unwrap().to_path_buf()] {
        for entry in fs::read_dir(directory).unwrap() {
            File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap()
                .set_times(FileTimes::new().set_modified(SystemTime::now() - cube_index_gc::GRACE * 2))
                .unwrap();
        }
    }
    let process = workspace_procs_testing::fake_process(10, 1, "jj", Some(f.root.to_str().unwrap()));
    let busy = workspace_procs_testing::StaticProcessTable::new(vec![process], 900);
    for processes in [
        &busy as &dyn workspace_procs::WorkspaceProcessTable,
        &workspace_procs_testing::UnreadableTable,
    ] {
        let report = crate::app::store_gc_index::collect_with_wait(
            &runner(&f),
            &f.root,
            Some(processes),
            Duration::ZERO,
            Duration::ZERO,
        );
        assert!(report.deferred, "{report:?}");
        assert!(orphan.exists() && stale_link.exists());
    }
    let report = crate::app::store_gc_index::collect(&runner(&f), &f.root, Some(&no_processes()));
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!((report.entries_removed, report.segments_removed), (1, 1));
    assert!(!orphan.exists() && !stale_link.exists());
    let after = stock_log(&f);
    assert!(after.status.success(), "{}", String::from_utf8_lossy(&after.stderr));
    assert_eq!(after.stdout, before.stdout);
    assert!(!String::from_utf8_lossy(&after.stderr).contains("Reindexing"));
}

#[test]
fn next_cube_command_recovers_but_does_not_interfere_with_a_live_collector() {
    let f = Fixture::new();
    let expected = f.jj(&f.root, LOG);
    let path = segment(&f, head_id(&f).trim());
    let saved = quarantine(&f, &path);
    let lock = crate::lock::RepoLock::acquire(&f.root.join(".jj/repo").join(cube_index_gc::LOCK)).unwrap();
    let started = Instant::now();
    for _ in 0..1000 {
        crate::app::store_gc_index::recover_before_jj(&f.ws).unwrap();
    }
    eprintln!("1000 recovery probes during active collection: {:?}", started.elapsed());
    assert!(!path.exists() && saved.exists(), "active collector owns the quarantine");
    drop(lock);
    assert_eq!(f.jj(&f.ws, LOG), expected);
    assert!(path.exists() && !saved.exists());
    let started = Instant::now();
    for _ in 0..1000 {
        crate::app::store_gc_index::recover_before_jj(&f.ws).unwrap();
    }
    eprintln!("1000 empty recovery probes: {:?}", started.elapsed());
}

#[test]
fn workspace_lease_restores_interrupted_index_cleanup() {
    let _env = crate::app::tests::support::ENV_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = Fixture::with_ws_path("pool/mono-agent-001");
    let database = f._dir.path().join("state.db");
    let upstream = f._dir.path().join("upstream");
    f.jj(
        f._dir.path(),
        &[
            "git",
            "clone",
            "--colocate",
            f.root.to_str().unwrap(),
            upstream.to_str().unwrap(),
        ],
    );
    f.jj(&f.root, &["git", "remote", "add", "origin", upstream.to_str().unwrap()]);
    let store = Store::open_at(&database).unwrap();
    store
        .upsert_repo(&RepoRecord {
            repo: "mono".into(),
            origin: upstream.display().to_string(),
            main_branch: "main".into(),
            workspace_root: f._dir.path().join("pool"),
            workspace_prefix: "mono-agent-".into(),
            source: Some(f.root.clone()),
            clone_command: None,
        })
        .unwrap();
    store
        .set_pool_metadata_i(
            crate::app::gc::POOL_GC_LAST_AT_KEY,
            crate::app::util::current_epoch_s().unwrap(),
        )
        .unwrap();
    let path = segment(&f, head_id(&f).trim());
    let saved = quarantine(&f, &path);
    let old_link_dir = f.root.join(".jj/repo/index/operations");
    fs::create_dir_all(&old_link_dir).unwrap();
    let legacy_name = "e".repeat(128);
    let legacy_saved = f
        .root
        .join(".jj/repo")
        .join(cube_index_gc::QUARANTINE)
        .join("operations")
        .join(&legacy_name);
    fs::create_dir_all(legacy_saved.parent().unwrap()).unwrap();
    fs::write(&legacy_saved, path.file_name().unwrap().as_encoded_bytes()).unwrap();
    // jj 0.46 reindex removes the old format's directory entirely.
    fs::remove_dir_all(&old_link_dir).unwrap();
    let stray = saved.parent().unwrap().join("stray");
    fs::write(&stray, "keep this recovery evidence").unwrap();
    let result = run_fixture_workspace(
        Cli::parse_from(["cube", "workspace", "lease", "mono", "--task", "index recovery"]),
        Some(&database),
        &runner(&f),
        &no_processes(),
    )
    .unwrap();
    assert!(result.payload["workspace"]["lease_id"].as_str().is_some());
    assert!(path.exists() && !saved.exists());
    assert!(old_link_dir.join(legacy_name).exists() && !legacy_saved.exists());
    assert!(stray.exists());
}

#[test]
fn index_waits_for_a_later_quiet_probe() {
    let f = Fixture::new();
    let fake = crate::app::tests::support::FakeRunner::new(vec![
        crate::app::tests::store_gc_tests::ps_command(&f.root, "jj\n"),
        crate::app::tests::store_gc_tests::ps_command(&f.root, ""),
    ]);
    let report = crate::app::store_gc_index::collect_with_wait(
        &fake,
        &f.root,
        None,
        Duration::from_secs(1),
        Duration::from_millis(1),
    );
    fake.assert_exhausted();
    assert!(!report.deferred && report.errors.is_empty(), "{report:?}");
}

#[test]
fn index_environment_switch_restores_quarantine_and_controls_orphan_removal() {
    let _env = crate::app::tests::support::ENV_MUTEX
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    let path = segment(&f, head_id(&f).trim());
    let orphan = path.parent().unwrap().join("f".repeat(128));
    fs::copy(&path, &orphan).unwrap();
    let stale = links(&f).join("f".repeat(128));
    let existing_link = fs::read(links(&f).join(head_id(&f).trim())).unwrap();
    fs::write(&stale, existing_link).unwrap();
    for path in [&orphan, &stale] {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(SystemTime::now() - cube_index_gc::GRACE * 2))
            .unwrap();
    }
    let saved = quarantine(&f, &path);
    // The disabled twin sets this before process startup, without racing
    // environment reads in other tests of the default binary.
    let disabled = std::env::var("CUBE_STORE_GC_INDEX").ok().as_deref() == Some("0");
    let report = crate::app::store_gc_index::collect(&runner(&f), &f.root, Some(&no_processes()));
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.restored, 1);
    let removed = u64::from(!disabled);
    assert_eq!((report.entries_removed, report.segments_removed), (removed, removed));
    assert_eq!(orphan.exists(), disabled);
    assert_eq!(stale.exists(), disabled);
    assert!(path.exists() && !saved.exists());
}
