use super::*;
use std::fs::{File, FileTimes};
use std::time::Instant;

struct Fixture {
    dir: tempfile::TempDir,
    now: SystemTime,
}

fn name(n: usize) -> String {
    format!("{n:0128x}")
}

impl Fixture {
    fn new() -> Self {
        let f = Self {
            dir: tempfile::tempdir().unwrap(),
            now: SystemTime::now(),
        };
        for dir in ["index/operations", "index/segments", "op_store/operations"] {
            fs::create_dir_all(f.repo().join(dir)).unwrap();
        }
        fs::write(f.repo().join("index/type"), "default").unwrap();
        f
    }

    fn repo(&self) -> &Path {
        self.dir.path()
    }

    fn age(&self, path: &Path) {
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(self.now - GRACE * 2))
            .unwrap();
    }

    fn segment(&self, n: usize, parent: Option<usize>, aged: bool) -> std::path::PathBuf {
        let mut bytes = 6_u32.to_le_bytes().to_vec();
        let parent = parent.map(name).unwrap_or_default();
        bytes.extend((parent.len() as u32).to_le_bytes());
        bytes.extend(parent.as_bytes());
        bytes.extend([0; 16]);
        let path = self.repo().join("index/segments").join(name(n));
        fs::write(&path, bytes).unwrap();
        if aged {
            self.age(&path);
        }
        path
    }

    fn link(&self, op: usize, segment: usize, kept: bool, modern: bool) -> std::path::PathBuf {
        let directory = if modern { "op_links" } else { "operations" };
        let dir = self.repo().join("index").join(directory);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name(op));
        let data = if modern {
            let mut bytes = vec![10, 64];
            let segment = name(segment);
            for i in (0..128).step_by(2) {
                bytes.push(u8::from_str_radix(&segment[i..i + 2], 16).unwrap());
            }
            // Changed-path fields are recognised, but their files stay alone.
            bytes.extend([16, 0, 26, 64]);
            bytes.extend([0; 64]);
            bytes
        } else {
            name(segment).into_bytes()
        };
        fs::write(&path, data).unwrap();
        self.age(&path);
        if kept {
            fs::write(self.repo().join("op_store/operations").join(name(op)), "operation").unwrap();
        }
        path
    }

    fn collect(&self) -> Report {
        collect_inner(self.repo(), true, || true, self.now, |_, _| {})
    }

    fn quarantine(&self, segment: usize) -> std::path::PathBuf {
        let saved = quarantine::location(self.repo(), "segments", &name(segment));
        fs::create_dir_all(saved.parent().unwrap()).unwrap();
        fs::rename(self.repo().join("index/segments").join(name(segment)), &saved).unwrap();
        saved
    }
}

#[test]
fn removed_operations_are_pruned_but_both_layouts_and_shared_parents_survive() {
    let f = Fixture::new();
    let root = f.segment(1, None, true);
    let left = f.segment(2, Some(1), true);
    let right = f.segment(3, Some(1), true);
    let orphan = f.segment(4, Some(1), true);
    let kept_left = f.link(1, 2, true, false);
    let kept_right = f.link(2, 3, true, true);
    let removed = f.link(3, 4, false, false);
    let changed = f.repo().join("index/changed_paths");
    fs::create_dir(&changed).unwrap();
    fs::write(changed.join("untouched"), "changed-path data").unwrap();
    let report = f.collect();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.entries_removed, 1);
    assert_eq!(report.segments_removed, 1);
    assert!(report.bytes_freed > 0);
    assert!(!removed.exists());
    assert!(!orphan.exists());
    for path in [root, left, right, kept_left, kept_right, changed.join("untouched")] {
        assert!(path.exists(), "{}", path.display());
    }
    assert!(!f.repo().join(QUARANTINE).exists());
}

#[test]
fn a_new_segment_published_during_the_initial_scan_is_retained() {
    let f = Fixture::new();
    let parent = f.segment(1, None, true);
    let report = collect_inner(
        f.repo(),
        true,
        || true,
        f.now,
        |point, _| {
            if point == Point::SegmentsScanned {
                f.segment(2, Some(1), false);
                f.link(1, 2, true, false);
            }
        },
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.segments_removed, 0);
    assert!(parent.exists());
}

#[test]
fn the_virtual_root_operation_is_retained_without_a_store_file() {
    let f = Fixture::new();
    let root = f.segment(1, None, true);
    let link = f.link(0, 1, false, false);
    assert!(!f.repo().join("op_store/operations").join(name(0)).exists());
    let report = f.collect();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.entries_removed + report.segments_removed, 0);
    assert!(root.exists() && link.exists());
}

#[test]
fn fresh_unlinked_segments_protect_their_old_parents() {
    let f = Fixture::new();
    let root = f.segment(1, None, true);
    let child = f.segment(2, Some(1), false);
    let report = f.collect();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.segments_removed, 0);
    assert!(root.exists() && child.exists());
}

#[test]
fn rewrites_before_and_after_the_last_age_check_survive() {
    for point in [Point::Scanned, Point::BeforeMove] {
        let f = Fixture::new();
        let first = f.segment(1, None, true);
        let second = f.segment(2, None, true);
        let mut rewritten = false;
        let report = collect_inner(
            f.repo(),
            true,
            || true,
            f.now,
            |at, path| {
                if at == point && !rewritten {
                    let replacement = f.repo().join("replacement");
                    fs::write(&replacement, fs::read(&first).unwrap()).unwrap();
                    fs::rename(replacement, &first).unwrap();
                    rewritten = true;
                }
                if at == Point::BeforeMove && path == second {
                    assert!(
                        first.exists(),
                        "fresh inode must be restored before moving the next segment"
                    );
                }
            },
        );
        assert!(report.errors.is_empty(), "{report:?}");
        assert!(first.exists());
        assert!(!second.exists());
        assert_eq!(report.restored, u64::from(point == Point::BeforeMove));
    }
}

#[test]
fn links_published_after_the_scan_restore_the_segment_and_its_parent() {
    let f = Fixture::new();
    let root = f.segment(1, None, true);
    let child = f.segment(2, Some(1), true);
    let report = collect_inner(
        f.repo(),
        true,
        || true,
        f.now,
        |point, _| {
            if point == Point::BatchMoved {
                f.link(1, 2, true, true);
            }
        },
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.restored, 2);
    assert!(root.exists() && child.exists());
}

#[test]
fn new_entry_directory_and_new_child_are_followed_after_the_scan() {
    let f = Fixture::new();
    let root = f.segment(1, None, true);
    let report = collect_inner(
        f.repo(),
        true,
        || true,
        f.now,
        |point, _| {
            if point == Point::BatchMoved {
                f.segment(2, Some(1), false);
                f.link(1, 2, true, true);
            }
        },
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.restored, 1);
    assert!(root.exists());
}

#[test]
fn running_or_uninspectable_earlier_process_defers_every_removal() {
    let f = Fixture::new();
    let segment = f.segment(1, None, true);
    let link = f.link(1, 1, false, false);
    let report = collect(f.repo(), true, || false);
    assert!(report.deferred);
    assert!(segment.exists() && link.exists());
}

#[test]
fn unreadable_unknown_and_unfollowable_data_keep_all_files_and_report() {
    for damage in 0..6 {
        let f = Fixture::new();
        let segment = f.segment(1, None, true);
        let link = f.link(1, 1, false, false);
        match damage {
            0 => {
                fs::write(&link, "not an id").unwrap();
            }
            1 => {
                fs::write(&segment, [7, 0, 0, 0]).unwrap();
            }
            2 => {
                f.segment(1, Some(999), true);
            }
            3 => {
                fs::create_dir(f.repo().join("index/new-layout")).unwrap();
            }
            4 => {
                fs::remove_file(&link).unwrap();
                fs::create_dir(&link).unwrap();
            }
            _ => {
                f.segment(1, Some(1), true);
            }
        }
        let report = f.collect();
        assert!(report.unreadable > 0 && !report.errors.is_empty(), "{report:?}");
        assert_eq!(report.entries_removed + report.segments_removed, 0);
        assert!(segment.exists() && link.exists());
    }
}

#[test]
fn unreadable_new_link_restores_the_entire_batch() {
    let f = Fixture::new();
    let segment = f.segment(1, None, true);
    let report = collect_inner(
        f.repo(),
        true,
        || true,
        f.now,
        |point, _| {
            if point == Point::BatchMoved {
                fs::write(f.repo().join("index/operations").join(name(1)), "invalid").unwrap();
            }
        },
    );
    assert_eq!(report.restored, 1);
    assert!(report.unreadable > 0);
    assert!(segment.exists());
}

#[test]
fn interrupted_run_recovers_even_when_removals_are_disabled_or_processes_busy() {
    for enabled in [false, true] {
        let f = Fixture::new();
        let segment = f.segment(1, None, true);
        f.link(1, 1, true, false);
        f.quarantine(1);
        let report = collect(f.repo(), enabled, || false);
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.restored, 1);
        assert!(segment.exists());
        assert!(!f.repo().join(QUARANTINE).exists());
    }
}

#[test]
fn interrupted_orphan_chain_can_be_collected_on_the_next_run() {
    let f = Fixture::new();
    f.segment(1, None, true);
    f.segment(2, Some(1), true);
    f.quarantine(2);
    let report = f.collect();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.restored, 1);
    assert_eq!(report.segments_removed, 2);
    assert!(!f.repo().join(QUARANTINE).exists());
}

#[test]
fn interruption_immediately_after_rename_is_recoverable() {
    let f = Fixture::new();
    let path = f.segment(1, None, true);
    let stopped = std::panic::catch_unwind(|| {
        collect_inner(
            f.repo(),
            true,
            || true,
            f.now,
            |point, _| {
                if point == Point::BeforeMove {
                    let replacement = f.repo().join("replacement");
                    fs::write(&replacement, fs::read(&path).unwrap()).unwrap();
                    fs::rename(replacement, &path).unwrap();
                }
                if point == Point::Moved {
                    panic!("simulate interruption after rename");
                }
            },
        );
    });
    assert!(stopped.is_err());
    assert!(!path.exists());
    let report = f.collect();
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.restored, 1);
    assert_eq!(report.segments_removed, 0);
    assert!(path.exists());
}

#[test]
fn rewritten_entry_or_reappearing_operation_is_put_back() {
    for rewrite_entry in [true, false] {
        let f = Fixture::new();
        let segment = f.segment(1, None, true);
        let link = f.link(1, 1, false, false);
        let report = collect_inner(
            f.repo(),
            true,
            || true,
            f.now,
            |point, path| {
                if point == Point::BeforeMove && path == link {
                    if rewrite_entry {
                        let replacement = f.repo().join("replacement");
                        fs::write(&replacement, fs::read(&link).unwrap()).unwrap();
                        fs::rename(replacement, &link).unwrap();
                    } else {
                        fs::write(f.repo().join("op_store/operations").join(name(1)), "operation").unwrap();
                    }
                }
            },
        );
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.restored, 1);
        assert_eq!(report.entries_removed + report.segments_removed, 0);
        assert!(link.exists() && segment.exists());
    }
}

#[test]
fn restoration_never_overwrites_a_concurrently_published_file() {
    let f = Fixture::new();
    let live = f.segment(1, None, true);
    let saved = f.quarantine(1);
    fs::write(&live, "new live contents").unwrap();
    let report = recover(f.repo());
    assert!(report.unreadable > 0);
    assert_eq!(fs::read_to_string(&live).unwrap(), "new live contents");
    assert!(saved.exists());
    fs::copy(&saved, &live).unwrap();
    assert!(recover(f.repo()).errors.is_empty());
    assert!(!saved.exists());
}

#[test]
fn synthetic_store_scale_and_repeated_cleanup() {
    let f = Fixture::new();
    let setup = Instant::now();
    let full_scale = std::env::var_os("CUBE_INDEX_GC_SCALE").is_some();
    let (segments, entries, retained) = if full_scale {
        (257_506, 389_096, 12_009)
    } else {
        (2_000, 3_000, 100)
    };
    for n in 0..segments {
        f.segment(n, (n != 0).then_some(0), true);
    }
    for n in 0..entries {
        f.link(n, n % segments, n < retained, false);
    }
    eprintln!(
        "synthetic setup: {entries} links, {segments} segments, {} ms",
        setup.elapsed().as_millis()
    );
    let started = Instant::now();
    let report = f.collect();
    eprintln!("synthetic cleanup: {} ms; {report:?}", started.elapsed().as_millis());
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.entries_removed, (entries - retained) as u64);
    assert_eq!(report.segments_removed, (segments - retained) as u64);
    for round in 0..3 {
        for n in 0..1000 {
            f.segment(segments + n, Some(0), true);
            f.link(entries + n, segments + n, false, false);
        }
        let started = Instant::now();
        let report = f.collect();
        eprintln!(
            "steady-activity round {round}: {} ms; {report:?}",
            started.elapsed().as_millis()
        );
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!((report.entries_removed, report.segments_removed), (1000, 1000));
        assert!(!f.repo().join(QUARANTINE).exists());
        assert_eq!(fs::read_dir(f.repo().join("index/segments")).unwrap().count(), retained);
        assert_eq!(
            fs::read_dir(f.repo().join("index/operations")).unwrap().count(),
            retained
        );
    }
}

#[test]
fn jj_temporary_files_are_ignored_in_every_index_directory() {
    let f = Fixture::new();
    f.segment(1, None, true);
    f.link(1, 1, false, false);
    f.link(2, 1, false, true);
    let mut temporary = Vec::new();
    for directory in ["index", "index/segments", "index/operations", "index/op_links"] {
        let path = f.repo().join(directory).join(".tmpabc123");
        fs::write(&path, "incomplete jj write").unwrap();
        temporary.push(path);
    }
    let report = collect_inner(
        f.repo(),
        true,
        || true,
        f.now,
        |point, _| {
            if point == Point::BatchMoved {
                fs::write(f.repo().join("index/op_links/.tmpduring"), "writing").unwrap();
            }
        },
    );
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!((report.entries_removed, report.segments_removed), (2, 1));
    assert!(temporary.iter().all(|path| path.exists()));
    assert!(f.repo().join("index/op_links/.tmpduring").exists());
}

#[test]
fn only_regular_jj_temporary_files_are_ignored() {
    let f = Fixture::new();
    let segment = f.segment(1, None, true);
    fs::create_dir(f.repo().join("index/segments/.tmpdirectory")).unwrap();
    let report = f.collect();
    assert!(report.unreadable > 0);
    assert!(segment.exists());
}

#[test]
fn fresh_rewrites_protect_old_parent_chains_during_moves() {
    for point in [Point::Scanned, Point::BeforeMove] {
        let f = Fixture::new();
        let root = f.segment(1, None, true);
        let parent = f.segment(2, Some(1), true);
        let child = f.segment(3, Some(2), true);
        let report = collect_inner(
            f.repo(),
            true,
            || true,
            f.now,
            |at, path| {
                if at == point && (point == Point::Scanned || path == child) {
                    f.segment(3, Some(2), false);
                }
            },
        );
        assert!(report.errors.is_empty(), "{report:?}");
        assert_eq!(report.segments_removed, 0);
        assert!(root.exists() && parent.exists() && child.exists());
    }
}

#[test]
fn disabled_removals_restore_quarantine_but_keep_old_orphans_and_links() {
    let f = Fixture::new();
    let segment = f.segment(1, None, true);
    let link = f.link(1, 1, false, false);
    let restored = f.segment(2, None, true);
    let saved = f.quarantine(2);
    let report = collect_inner(f.repo(), false, || true, f.now, |_, _| {});
    assert!(report.errors.is_empty(), "{report:?}");
    assert_eq!(report.restored, 1);
    assert_eq!((report.entries_removed, report.segments_removed), (0, 0));
    assert!(segment.exists() && link.exists() && restored.exists());
    assert!(!saved.exists());
}

#[test]
fn recovery_recreates_a_removed_legacy_link_directory_and_reports_strays() {
    let f = Fixture::new();
    f.segment(1, None, true);
    let link = f.link(1, 1, true, false);
    let saved = quarantine::location(f.repo(), "operations", &name(1));
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    fs::rename(&link, &saved).unwrap();
    fs::remove_dir(link.parent().unwrap()).unwrap();
    let stray = f.repo().join(QUARANTINE).join("stray");
    fs::write(&stray, "preserve me").unwrap();
    let report = recover(f.repo());
    assert_eq!(report.restored, 1);
    assert_eq!(report.unreadable, 1);
    assert!(link.exists() && stray.exists() && !saved.exists());
}
