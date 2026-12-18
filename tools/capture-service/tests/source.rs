//! Source overlays: what an upload accepts, and what applying it may touch.
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

use capture_protocol::sha256_hex;
use capture_protocol::source::content_digest;
use capture_protocol::v1::source_entry::Change;
use capture_protocol::v1::{PinnedSource, RegularFile, SourceEntry, SourceFileChunk, SourceHandle, SourceManifest};
use capture_runner::overlay::{apply, read_manifest, reconcile};
use capture_service::refusal::Refusal;
use capture_service::source::{SpoolBudget, UploadStore, materialize};
use tonic::Code;

const CLIENT: &str = "urn:capture:client:engine-a";

struct Store {
    root: tempfile::TempDir,
    store: UploadStore,
}

fn store() -> Store {
    let root = tempfile::tempdir().unwrap();
    for name in ["uploads", "jobs"] {
        fs::create_dir(root.path().join(name)).unwrap();
    }
    let store = UploadStore {
        directory: root.path().join("uploads"),
        upload_bytes: 1024,
        retention_ms: 60_000,
        spool_bytes: 1 << 20,
        service_root: root.path().into(),
        budget: SpoolBudget::new(),
        publication: Default::default(),
    };
    Store { root, store }
}

impl Store {
    fn kept(&self) -> usize {
        fs::read_dir(&self.store.directory).unwrap().count()
    }
}

fn entry(path: &str, change: Change) -> SourceEntry {
    SourceEntry {
        path: path.into(),
        change: Some(change),
    }
}

fn file(path: &str, content: &str, executable: bool) -> SourceEntry {
    entry(
        path,
        Change::File(RegularFile {
            size: content.len() as u64,
            sha256: sha256_hex(content.as_bytes()),
            executable,
        }),
    )
}

fn manifest(entries: Vec<SourceEntry>) -> SourceManifest {
    let base = PinnedSource {
        repository: "mono".into(),
        commit_sha: "a".repeat(40),
        ..Default::default()
    };
    SourceManifest {
        content_digest: content_digest(&base, &entries),
        base: Some(base),
        entries,
    }
}

fn chunk(path: &str, offset: u64, data: &str) -> SourceFileChunk {
    SourceFileChunk {
        path: path.into(),
        offset,
        data: data.into(),
    }
}

fn upload(store: &UploadStore, manifest: SourceManifest, chunks: &[SourceFileChunk]) -> Result<SourceHandle, Refusal> {
    let mut upload = store.begin(CLIENT, "upload", manifest)?;
    for chunk in chunks {
        upload.chunk("upload", chunk.clone())?;
    }
    upload.finish()
}

/// Upload a manifest whose files' contents are given in manifest order.
fn accepted(store: &UploadStore, entries: Vec<SourceEntry>, contents: &[&str]) -> SourceHandle {
    let files = entries.iter().filter(|e| matches!(e.change, Some(Change::File(_))));
    let chunks: Vec<_> = files
        .zip(contents)
        .filter(|(_, content)| !content.is_empty())
        .map(|(entry, content)| chunk(&entry.path, 0, content))
        .collect();
    upload(store, manifest(entries), &chunks).unwrap()
}

#[test]
fn an_uploaded_overlay_applies_exactly_and_nothing_else_may_differ() {
    let store = store();
    let entries = vec![
        file("edit.sh", "after", true),
        entry("old.txt", Change::Deleted(true)),
        entry("swap/child", Change::Deleted(true)),
        file("swap", "now a file", false),
        file("nested/new.txt", "new", false),
        file("nested/empty", "", false),
        entry("nested/link", Change::SymlinkTarget("../edit.sh".into())),
    ];
    let contents = ["after", "now a file", "new", ""];
    let handle = accepted(&store.store, entries.clone(), &contents);
    // A lost reply is retried by uploading again.
    assert_eq!(accepted(&store.store, entries, &contents).handle, handle.handle);
    assert_eq!(store.kept(), 1);
    let other = store.store.lookup("urn:capture:client:engine-b", &handle.handle);
    assert_eq!(other.unwrap_err().code(), Code::NotFound);
    let (directory, _) = store.store.lookup(CLIENT, &handle.handle).unwrap();

    // The job keeps its own copy however long the handle lasts.
    let source = store.root.path().join("jobs/source");
    materialize(&directory, &source).unwrap();
    fs::remove_dir_all(&directory).unwrap();

    let workspace = store.root.path().join("workspace");
    fs::create_dir_all(workspace.join("swap")).unwrap();
    for (path, content) in [("edit.sh", "before"), ("old.txt", "old"), ("swap/child", "child")] {
        fs::write(workspace.join(path), content).unwrap();
    }
    let applied = apply(&source, &workspace, &read_manifest(&source).unwrap()).unwrap();
    let read = |path: &str| fs::read_to_string(workspace.join(path)).unwrap();
    assert_eq!(read("nested/link"), "after");
    assert_eq!(read("swap"), "now a file");
    assert_eq!(read("nested/empty"), "");
    assert!(!workspace.join("old.txt").exists());
    let mode = fs::metadata(workspace.join("edit.sh")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);

    let differing: Vec<&str> = applied.changed.iter().map(String::as_str).collect();
    let differing = differing.join("\n");
    reconcile(&applied, &differing, &workspace).unwrap();
    let stray = reconcile(&applied, &format!("{differing}\nstray"), &workspace).unwrap_err();
    assert!(stray.to_string().contains("outside the uploaded overlay"), "{stray}");
    // A change the version-control view cannot see is an ignored file.
    let hidden = reconcile(&applied, &differing.replace("nested/new.txt", ""), &workspace).unwrap_err();
    assert!(hidden.to_string().contains("ignored"), "{hidden}");
    assert!(!workspace.join("nested/new.txt").exists());
}

#[test]
fn oversized_interrupted_and_corrupted_uploads_leave_nothing_behind() {
    let mut store = store();
    let one = || manifest(vec![file("a", "abcdef", false)]);
    let large = manifest(vec![file("a", &"x".repeat(1025), false)]);
    let refused = upload(&store.store, large, &[]).unwrap_err();
    assert_eq!(refused.code(), Code::ResourceExhausted);
    for chunks in [
        vec![chunk("a", 0, "abcdefg")],
        vec![chunk("a", 0, "abc"), chunk("a", 3, "defg")],
        vec![chunk("a", 1, "bcdef")],
        vec![chunk("b", 0, "abcdef")],
        vec![chunk("a", 0, "abcdef"), chunk("a", 6, "g")],
        // Interrupted before all declared content arrived.
        vec![chunk("a", 0, "abc")],
        vec![],
        // The right length with the wrong bytes.
        vec![chunk("a", 0, "abcdeX")],
    ] {
        let status = upload(&store.store, one(), &chunks).unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{chunks:?}");
    }
    let mut switched = store.store.begin(CLIENT, "upload", one()).unwrap();
    let status = switched.chunk("another", chunk("a", 0, "abcdef")).unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    drop(switched);
    assert_eq!(store.kept(), 0);

    store.store.spool_bytes = 4;
    let full = upload(&store.store, one(), &[]).unwrap_err();
    assert_eq!(full.code(), Code::ResourceExhausted);
    assert_eq!(store.kept(), 0);
}

#[test]
fn unsafe_manifests_are_rejected_before_any_content() {
    let store = store();
    let unsupported = SourceEntry {
        path: "a".into(),
        change: None,
    };
    let mut bad: Vec<SourceManifest> = [
        file("../x", "", false),
        file("/x", "", false),
        file("vendor/.git/HEAD", "", false),
        file(".gitmodules", "", false),
        entry("a", Change::SymlinkTarget("../x".into())),
        entry("a", Change::SymlinkTarget("/etc/passwd".into())),
        entry("a", Change::Deleted(false)),
        unsupported,
    ]
    .into_iter()
    .map(|entry| manifest(vec![entry]))
    .collect();
    let mut digest = manifest(vec![file("a", "", false)]);
    digest.content_digest = "0".repeat(64);
    let mut unpinned = manifest(vec![file("a", "", false)]);
    unpinned.base.as_mut().unwrap().commit_sha = "main".into();
    bad.extend([digest, unpinned]);
    for manifest in bad {
        let status = upload(&store.store, manifest.clone(), &[]).unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{manifest:?}");
    }
    assert_eq!(store.kept(), 0);
}

#[test]
fn expired_handles_are_refused_then_removed() {
    let mut store = store();
    store.store.retention_ms = 0;
    let handle = accepted(&store.store, vec![file("a", "a", false)], &["a"]).handle;
    let expired = store.store.lookup(CLIENT, &handle).unwrap_err();
    assert_eq!(expired.code(), Code::FailedPrecondition);
    store.store.expire().unwrap();
    assert_eq!(store.kept(), 0);
    assert_eq!(store.store.lookup(CLIENT, &handle).unwrap_err().code(), Code::NotFound);
}

#[test]
fn applying_never_writes_through_links_or_into_submodules() {
    let store = store();
    let root = store.root.path();
    let workspace = root.join("workspace");
    let outside = root.join("outside");
    for directory in [&workspace, &outside, &workspace.join("nested/.git")] {
        fs::create_dir_all(directory).unwrap();
    }
    symlink(&outside, workspace.join("out")).unwrap();
    fs::write(
        workspace.join(".gitmodules"),
        "[submodule \"lib\"]\n\tpath = vendor/lib\n",
    )
    .unwrap();

    for (entry, expected) in [
        (file("out/x", "a", false), "not a real directory"),
        (file("nested/x", "a", false), "nested repository"),
        (file("vendor/lib/x", "a", false), "submodules are unsupported"),
        (entry("jump", Change::SymlinkTarget("out/x".into())), "escapes"),
    ] {
        let path = entry.path.clone();
        let contents: &[&str] = if matches!(entry.change, Some(Change::File(_))) {
            &["a"]
        } else {
            &[]
        };
        let handle = accepted(&store.store, vec![entry], contents).handle;
        let (source, manifest) = store.store.lookup(CLIENT, &handle).unwrap();
        let error = apply(&source, &workspace, &manifest).unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{path}: {error:#}");
    }
    assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
}

#[test]
fn concurrent_uploads_reserve_spool_space_before_writing() {
    let mut s = store();
    s.store.spool_bytes = 10;
    s.store.upload_bytes = 10;
    let six = || manifest(vec![file("a", "abcdef", false)]);

    // First upload reserves 6 bytes before writing anything.
    let first = s.store.begin(CLIENT, "u1", six()).unwrap();
    // Second 6-byte upload would exceed the 10-byte spool ceiling and must be refused.
    let err = s.store.begin(CLIENT, "u2", six()).err().unwrap();
    assert_eq!(err.code(), Code::ResourceExhausted);
    assert_eq!(s.store.budget.reserved_bytes(), 6);

    // Dropping the first upload releases its reservation.
    drop(first);
    assert_eq!(s.store.budget.reserved_bytes(), 0);
    let mut second = s.store.begin(CLIENT, "u2", six()).unwrap();

    // Writing chunks converts reserved bytes into on-disk usage without double-counting.
    s.store.spool_bytes = 12;
    second.chunk("u2", chunk("a", 0, "abc")).unwrap();
    assert_eq!(s.store.budget.reserved_bytes(), 3);
    let third = s.store.begin(CLIENT, "u3", six()).unwrap();
    assert_eq!(s.store.budget.reserved_bytes(), 9);
    drop(third);
    drop(second);
    assert_eq!(s.store.budget.reserved_bytes(), 0);
}

#[test]
fn concurrent_identical_publications_and_expiry_are_serialized() {
    let mut s = store();
    s.store.retention_ms = 0;
    let barrier = std::sync::Barrier::new(3);
    std::thread::scope(|scope| {
        let barrier = &barrier;
        let store = &s.store;
        let workers: Vec<_> = (0..2)
            .map(|_| {
                scope.spawn(move || {
                    for _ in 0..32 {
                        let upload = store
                            .begin(CLIENT, "retry", manifest(vec![file("a", "", false)]))
                            .unwrap();
                        barrier.wait();
                        upload.finish().unwrap();
                        barrier.wait();
                    }
                })
            })
            .collect();
        for _ in 0..32 {
            barrier.wait();
            store.expire().unwrap();
            barrier.wait();
        }
        for worker in workers {
            worker.join().unwrap();
        }
    });
    s.store.expire().unwrap();
    assert_eq!(s.kept(), 0);
}
