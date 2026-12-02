//! Tests for the checkout view: the file set a guest can reach, the read-only
//! guarantee, and path confinement.
//!
//! [`Guest`] drives the same host entry points the component linker binds, so
//! each assertion is about what a real component would observe through
//! `std::fs`, not about the index's internals.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Once;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use tempfile::{TempDir, tempdir};
use wasmtime::component::Resource;
use wasmtime_wasi::p2::FsResult;
use wasmtime_wasi::p2::bindings::filesystem::preopens as wasi_preopens;
use wasmtime_wasi::p2::bindings::sync::filesystem::types as wasi_fs;
use wasmtime_wasi::p2::bindings::sync::filesystem::types::{
    DescriptorFlags, DescriptorType, ErrorCode, OpenFlags, PathFlags,
};

use crate::external::sandbox::{
    AccessScope, CopyMode, HostCeiling, create_sandbox, materialize_allowlist, sweep_stale_sandbox_cache_with,
};
use crate::input::{ChangeKind, ChangeSet, ChangedFile, SourceTree};
use crate::source_tree::LocalSourceTree;

use super::{
    CheckFilesystem, FileState, FilteredFsView, GuestWasi, RepoView, ViewBuild, classify_one, prepare_check_filesystem,
    prepare_check_filesystem_with_sweep,
};

type Fd = Resource<wasi_fs::Descriptor>;

/// A second handle on the same descriptor, as the guest passes on each call.
fn borrowed(fd: &Fd) -> Fd {
    Resource::new_borrow(fd.rep())
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    fs::create_dir_all(path.parent().expect("fixture path has a parent")).expect("create fixture dirs");
    fs::write(path, contents).expect("write fixture file");
}

fn changeset(paths: &[&str]) -> ChangeSet {
    ChangeSet::new(
        paths
            .iter()
            .map(|path| ChangedFile {
                path: PathBuf::from(path),
                kind: ChangeKind::Modified,
                old_path: None,
            })
            .collect(),
    )
}

/// The paths every scope test expects a whole-repo check to see in
/// [`checkout`].
const TRACKED: [&str; 7] = [
    ".github/workflows/ci.yml",
    ".gitignore",
    "README.md",
    "docs/deep/notes.md",
    "docs/guide.md",
    "src/lib.rs",
    "src/main.rs",
];

/// Files that are physically in [`checkout`] but must never be visible.
const HIDDEN: [&str; 4] = ["ignored/secret.txt", "build.log", ".git/HEAD", ".jj/repo/store/data"];

/// A checkout holding one of everything that must stay invisible to a
/// whole-repo check: gitignored files and VCS internals.
fn checkout() -> (TempDir, LocalSourceTree) {
    let dir = tempdir().expect("create checkout");
    let root = dir.path();
    for path in TRACKED {
        write(root, path, &format!("contents of {path}\n"));
    }
    write(root, ".gitignore", "/ignored/\n*.log\n");
    for path in HIDDEN {
        write(root, path, &format!("must stay hidden: {path}\n"));
    }
    let tree = LocalSourceTree::new(root).expect("source tree");
    (dir, tree)
}

/// Resolve `scope` over a checkout on disk. Such a checkout must be served as a
/// view; the `View` variant owns no directory, so reaching it is also the proof
/// that nothing was materialised.
fn view_for(dir: &TempDir, tree: &dyn SourceTree, changed: &[&str], scope: AccessScope) -> RepoView {
    match prepare_check_filesystem(&changeset(changed), scope, tree, &HostCeiling::new(dir.path()))
        .expect("prepare check filesystem")
    {
        CheckFilesystem::View(view) => view,
        CheckFilesystem::Materialized(_) => panic!("a checkout on disk must not be materialised into a sandbox"),
    }
}

/// Every file under `root` with its bytes.
fn files_on_disk(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn visit(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                visit(root, &path, files);
            } else {
                let relative = path.strip_prefix(root).expect("under root").to_path_buf();
                files.insert(relative, fs::read(&path).expect("read file"));
            }
        }
    }
    let mut files = BTreeMap::new();
    visit(root, root, &mut files);
    files
}

/// Every entry under `root` — files, directories and links — with its content
/// and modification time. Two equal snapshots mean nothing was created,
/// deleted, renamed, truncated, rewritten or re-timestamped in between.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (String, Option<SystemTime>)> {
    fn visit(dir: &Path, entries: &mut BTreeMap<PathBuf, (String, Option<SystemTime>)>) {
        for entry in fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            let meta = fs::symlink_metadata(&path).expect("lstat");
            let content = if meta.file_type().is_symlink() {
                format!("link -> {}", fs::read_link(&path).expect("read link").display())
            } else if meta.is_dir() {
                "dir".to_owned()
            } else {
                format!("file {:?}", fs::read(&path).expect("read file"))
            };
            entries.insert(path.clone(), (content, meta.modified().ok()));
            if meta.is_dir() {
                visit(&path, entries);
            }
        }
    }
    let mut entries = BTreeMap::new();
    visit(root, &mut entries);
    entries
}

/// Plays the guest side of `wasi:filesystem` against a view.
struct Guest {
    wasi: GuestWasi,
    root: Fd,
}

impl Guest {
    fn over(view: RepoView) -> Self {
        let mut wasi = GuestWasi::with_repo_view(view).expect("guest filesystem");
        let mut preopens = wasi_preopens::Host::get_directories(&mut wasi.filesystem()).expect("preopens");
        assert_eq!(preopens.len(), 1, "the view is the guest's only preopen");
        let (root, name) = preopens.remove(0);
        assert_eq!(name, "/");
        Self { wasi, root }
    }

    fn root(&self) -> Fd {
        borrowed(&self.root)
    }

    /// Make one host call and report its outcome the way the guest receives
    /// it: as a WASI error code.
    fn call<T>(&mut self, call: impl FnOnce(&mut FilteredFsView<'_>) -> FsResult<T>) -> Result<T, ErrorCode> {
        let result = call(&mut self.wasi.filesystem());
        result.map_err(|err| {
            wasi_fs::Host::convert_error_code(&mut self.wasi.filesystem(), err).expect("a WASI error code, not a trap")
        })
    }

    fn open_with(&mut self, dir: &Fd, path: &str, open: OpenFlags, flags: DescriptorFlags) -> Result<Fd, ErrorCode> {
        let (dir, path) = (borrowed(dir), path.to_owned());
        self.call(|fs| wasi_fs::HostDescriptor::open_at(fs, dir, PathFlags::SYMLINK_FOLLOW, path, open, flags))
    }

    fn open(&mut self, dir: &Fd, path: &str) -> Result<Fd, ErrorCode> {
        self.open_with(dir, path, OpenFlags::empty(), DescriptorFlags::READ)
    }

    /// The error a read-only open of `path` from `/` fails with, if it fails.
    fn open_error(&mut self, path: &str) -> Option<ErrorCode> {
        let root = self.root();
        match self.open(&root, path) {
            Ok(fd) => {
                self.close(fd);
                None
            }
            Err(code) => Some(code),
        }
    }

    fn close(&mut self, fd: Fd) {
        wasi_fs::HostDescriptor::drop(&mut self.wasi.filesystem(), fd).expect("close descriptor");
    }

    fn read_fd(&mut self, fd: &Fd) -> Result<Vec<u8>, ErrorCode> {
        let fd = borrowed(fd);
        self.call(|fs| wasi_fs::HostDescriptor::read(fs, fd, 1 << 20, 0))
            .map(|(bytes, _end_of_stream)| bytes)
    }

    fn read(&mut self, path: &str) -> Result<Vec<u8>, ErrorCode> {
        let root = self.root();
        let fd = self.open(&root, path)?;
        let bytes = self.read_fd(&fd);
        self.close(fd);
        bytes
    }

    fn stat_type(&mut self, dir: &Fd, path: &str) -> Result<DescriptorType, ErrorCode> {
        let (dir, path) = (borrowed(dir), path.to_owned());
        self.call(|fs| wasi_fs::HostDescriptor::stat_at(fs, dir, PathFlags::empty(), path))
            .map(|stat| stat.type_)
    }

    fn list(&mut self, dir: &Fd) -> Result<Vec<(String, DescriptorType)>, ErrorCode> {
        let dir = borrowed(dir);
        let stream = self.call(|fs| wasi_fs::HostDescriptor::read_directory(fs, dir))?;
        let mut entries = Vec::new();
        loop {
            let next = Resource::new_borrow(stream.rep());
            match self.call(|fs| wasi_fs::HostDirectoryEntryStream::read_directory_entry(fs, next))? {
                Some(entry) => entries.push((entry.name, entry.type_)),
                None => break,
            }
        }
        wasi_fs::HostDirectoryEntryStream::drop(&mut self.wasi.filesystem(), stream).expect("close listing");
        Ok(entries)
    }

    fn names(&mut self, dir: &Fd) -> Vec<String> {
        let entries = self.list(dir).expect("list directory");
        entries.into_iter().map(|(name, _)| name).collect()
    }

    /// Every file reachable by listing directories from `/`, with the bytes the
    /// guest reads from it.
    fn walk(&mut self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let root = self.root();
        self.walk_dir(&root, Path::new(""), &mut files);
        files
    }

    fn walk_dir(&mut self, dir: &Fd, prefix: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for (name, entry_type) in self.list(dir).expect("list directory") {
            let path = prefix.join(&name);
            if entry_type == DescriptorType::Directory {
                let child = self.open(dir, &name).expect("open listed directory");
                self.walk_dir(&child, &path, files);
                self.close(child);
            } else {
                let bytes = self.read(path.to_str().expect("utf-8 path")).expect("read listed file");
                files.insert(path, bytes);
            }
        }
    }
}

// --- Same file set as the materialised sandbox ---

#[test]
fn guest_reaches_exactly_the_files_a_materialised_sandbox_holds() {
    let (dir, tree) = checkout();
    let ceiling = HostCeiling::new(dir.path());
    // `deleted.rs` is in the changeset but not in the tree, like a deleted file.
    let changed = ["README.md", "src/lib.rs", "deleted.rs"];
    let scopes = [
        AccessScope::ModifiedOnly,
        AccessScope::WholeRepo,
        AccessScope::Globs(vec!["docs/**".to_owned()]),
        AccessScope::ExplicitFiles(vec![PathBuf::from("src/main.rs"), PathBuf::from("missing.rs")]),
    ];

    for scope in scopes {
        let sandbox = create_sandbox(&changeset(&changed), scope.clone(), &tree, &ceiling).expect("materialise");
        let materialised = files_on_disk(sandbox.root.path());

        let mut guest = Guest::over(view_for(&dir, &tree, &changed, scope.clone()));
        let visible = guest.walk();

        assert!(!visible.is_empty(), "{scope:?} must expose something");
        assert_eq!(
            visible, materialised,
            "{scope:?}: the view and the sandbox must hold the same paths and bytes"
        );
        assert_eq!(
            visible.keys().cloned().collect::<Vec<_>>(),
            sandbox.allowed_paths,
            "{scope:?}: the view must expose exactly the sandbox's allowlist"
        );
    }
}

#[test]
fn whole_repo_view_hides_gitignored_files_and_vcs_internals() {
    let (dir, tree) = checkout();
    let mut guest = Guest::over(view_for(&dir, &tree, &[], AccessScope::WholeRepo));
    let root = guest.root();

    let visible: BTreeSet<PathBuf> = guest.walk().into_keys().collect();
    assert_eq!(visible, TRACKED.iter().map(PathBuf::from).collect::<BTreeSet<_>>());

    for hidden in HIDDEN.into_iter().chain(["ignored", ".git", ".jj", ".jj/repo"]) {
        assert!(
            dir.path().join(hidden).exists(),
            "{hidden} is physically in the checkout"
        );
        assert_eq!(guest.open_error(hidden), Some(ErrorCode::NoEntry), "open {hidden}");
        assert_eq!(
            guest.stat_type(&root, hidden).err(),
            Some(ErrorCode::NoEntry),
            "stat {hidden}"
        );
    }
    let listed = guest.names(&root);
    assert_eq!(listed, [".github", ".gitignore", "README.md", "docs", "src"]);
}

#[test]
fn files_outside_a_narrow_scope_do_not_exist_for_the_guest() {
    let (dir, tree) = checkout();
    let mut guest = Guest::over(view_for(&dir, &tree, &["src/lib.rs"], AccessScope::ModifiedOnly));
    let root = guest.root();

    assert_eq!(
        guest.read("src/lib.rs").expect("read changed file"),
        b"contents of src/lib.rs\n"
    );

    // A sibling in the same real directory, a file elsewhere, and a directory
    // with no visible file are all absent by every route the guest has.
    for absent in ["src/main.rs", "README.md", "docs", "docs/guide.md"] {
        assert!(
            dir.path().join(absent).exists(),
            "{absent} is physically in the checkout"
        );
        assert_eq!(guest.open_error(absent), Some(ErrorCode::NoEntry), "open {absent}");
        assert_eq!(
            guest.stat_type(&root, absent).err(),
            Some(ErrorCode::NoEntry),
            "stat {absent}"
        );
        let (dir_fd, path) = (guest.root(), absent.to_owned());
        let hash = guest.call(|fs| wasi_fs::HostDescriptor::metadata_hash_at(fs, dir_fd, PathFlags::empty(), path));
        assert_eq!(hash.err(), Some(ErrorCode::NoEntry), "metadata-hash {absent}");
    }

    assert_eq!(guest.names(&root), ["src"]);
    let src = guest.open(&root, "src").expect("open src");
    assert_eq!(
        guest.list(&src).expect("list src"),
        [("lib.rs".to_owned(), DescriptorType::RegularFile)]
    );
    assert_eq!(guest.stat_type(&root, "src"), Ok(DescriptorType::Directory));
    assert_eq!(guest.stat_type(&src, "lib.rs"), Ok(DescriptorType::RegularFile));
}

// --- The guest cannot change the checkout ---

#[test]
fn every_mutating_call_is_refused_and_the_checkout_is_untouched() {
    let (dir, tree) = checkout();
    let before = snapshot(dir.path());
    let mut guest = Guest::over(view_for(&dir, &tree, &[], AccessScope::WholeRepo));
    let root = guest.root();
    let file = guest.open(&root, "README.md").expect("open a visible file");
    let docs = guest.open(&root, "docs").expect("open a visible directory");
    let read_write = DescriptorFlags::READ | DescriptorFlags::WRITE;

    let mut attempts: Vec<(&str, Result<(), ErrorCode>)> = vec![
        (
            "create a file",
            guest
                .open_with(&root, "new.txt", OpenFlags::CREATE, read_write)
                .map(drop),
        ),
        (
            "create a file in a subdirectory",
            guest
                .open_with(&docs, "new.md", OpenFlags::CREATE, read_write)
                .map(drop),
        ),
        (
            "truncate on open",
            guest
                .open_with(&root, "README.md", OpenFlags::TRUNCATE, DescriptorFlags::READ)
                .map(drop),
        ),
        (
            "open for writing",
            guest
                .open_with(&root, "README.md", OpenFlags::empty(), read_write)
                .map(drop),
        ),
    ];

    let fd = || borrowed(&file);
    let at = || borrowed(&root);
    let name = |name: &str| name.to_owned();
    let now = || wasi_fs::NewTimestamp::Now;
    attempts.extend([
        (
            "write",
            guest
                .call(|fs| wasi_fs::HostDescriptor::write(fs, fd(), b"overwritten".to_vec(), 0))
                .map(drop),
        ),
        (
            "write-via-stream",
            guest
                .call(|fs| wasi_fs::HostDescriptor::write_via_stream(fs, fd(), 0))
                .map(drop),
        ),
        (
            "append-via-stream",
            guest
                .call(|fs| wasi_fs::HostDescriptor::append_via_stream(fs, fd()))
                .map(drop),
        ),
        (
            "set-size",
            guest.call(|fs| wasi_fs::HostDescriptor::set_size(fs, fd(), 0)),
        ),
        (
            "set-times",
            guest.call(|fs| wasi_fs::HostDescriptor::set_times(fs, fd(), now(), now())),
        ),
        (
            "set-times-at",
            guest.call(|fs| {
                wasi_fs::HostDescriptor::set_times_at(fs, at(), PathFlags::empty(), name("README.md"), now(), now())
            }),
        ),
        (
            "create-directory-at",
            guest.call(|fs| wasi_fs::HostDescriptor::create_directory_at(fs, at(), name("newdir"))),
        ),
        (
            "link-at",
            guest.call(|fs| {
                wasi_fs::HostDescriptor::link_at(fs, at(), PathFlags::empty(), name("README.md"), at(), name("hard.md"))
            }),
        ),
        (
            "remove-directory-at",
            guest.call(|fs| wasi_fs::HostDescriptor::remove_directory_at(fs, at(), name("docs/deep"))),
        ),
        (
            "rename-at",
            guest.call(|fs| wasi_fs::HostDescriptor::rename_at(fs, at(), name("README.md"), at(), name("MOVED.md"))),
        ),
        (
            "symlink-at",
            guest.call(|fs| wasi_fs::HostDescriptor::symlink_at(fs, at(), name("README.md"), name("link.md"))),
        ),
        (
            "unlink-file-at",
            guest.call(|fs| wasi_fs::HostDescriptor::unlink_file_at(fs, at(), name("README.md"))),
        ),
    ]);

    for (what, outcome) in attempts {
        assert_eq!(outcome, Err(ErrorCode::NotPermitted), "{what} must be refused");
    }
    assert_eq!(
        guest.read_fd(&file).expect("the file is still readable"),
        b"contents of README.md\n"
    );
    assert_eq!(snapshot(dir.path()), before, "the checkout must be exactly as it was");
}

/// The view's refusal is not the only thing standing between a guest and the
/// checkout: the root is preopened read-only, so wasmtime's own host refuses
/// the same operations when called with no filter in front of it at all.
#[test]
fn read_only_preopen_refuses_writes_without_the_filter() {
    let (dir, tree) = checkout();
    let before = snapshot(dir.path());
    let mut wasi =
        GuestWasi::with_repo_view(view_for(&dir, &tree, &[], AccessScope::WholeRepo)).expect("guest filesystem");
    let root = wasi.host_root().expect("a view has a host root");
    let at = || borrowed(&root);
    let name = |name: &str| name.to_owned();
    let read_write = DescriptorFlags::READ | DescriptorFlags::WRITE;

    let mut raw = wasi.unfiltered_filesystem();
    let file = wasi_fs::HostDescriptor::open_at(
        &mut raw,
        at(),
        PathFlags::empty(),
        name("README.md"),
        OpenFlags::empty(),
        DescriptorFlags::READ,
    )
    .expect("reading is allowed");

    let refused = [
        (
            "create",
            wasi_fs::HostDescriptor::open_at(
                &mut raw,
                at(),
                PathFlags::empty(),
                name("new.txt"),
                OpenFlags::CREATE,
                read_write,
            )
            .is_err(),
        ),
        (
            "open for writing",
            wasi_fs::HostDescriptor::open_at(
                &mut raw,
                at(),
                PathFlags::empty(),
                name("README.md"),
                OpenFlags::empty(),
                read_write,
            )
            .is_err(),
        ),
        (
            "write",
            wasi_fs::HostDescriptor::write(&mut raw, borrowed(&file), b"overwritten".to_vec(), 0).is_err(),
        ),
        (
            "set-size",
            wasi_fs::HostDescriptor::set_size(&mut raw, borrowed(&file), 0).is_err(),
        ),
        (
            "create-directory-at",
            wasi_fs::HostDescriptor::create_directory_at(&mut raw, at(), name("newdir")).is_err(),
        ),
        (
            "rename-at",
            wasi_fs::HostDescriptor::rename_at(&mut raw, at(), name("README.md"), at(), name("MOVED.md")).is_err(),
        ),
        (
            "unlink-file-at",
            wasi_fs::HostDescriptor::unlink_file_at(&mut raw, at(), name("README.md")).is_err(),
        ),
    ];

    for (what, was_refused) in refused {
        assert!(was_refused, "{what} must be refused by the read-only preopen");
    }
    assert_eq!(snapshot(dir.path()), before, "the checkout must be exactly as it was");
}

// --- Path and descriptor confinement ---

#[test]
fn guest_paths_cannot_leave_the_view() {
    let (dir, tree) = checkout();
    let mut guest = Guest::over(view_for(&dir, &tree, &["src/lib.rs"], AccessScope::ModifiedOnly));
    let root = guest.root();
    let src = guest.open(&root, "src").expect("open src");

    for (path, expected) in [
        ("..", ErrorCode::NotPermitted),
        ("../etc/passwd", ErrorCode::NotPermitted),
        ("src/../..", ErrorCode::NotPermitted),
        ("src/../../README.md", ErrorCode::NotPermitted),
        ("/etc/passwd", ErrorCode::NotPermitted),
        ("/src/lib.rs", ErrorCode::NotPermitted),
        ("", ErrorCode::NoEntry),
        ("src/lib.rs/..", ErrorCode::NotDirectory),
        ("src/lib.rs/", ErrorCode::NotDirectory),
        ("src/lib.rs/more", ErrorCode::NotDirectory),
        // Names are matched exactly, whatever the host filesystem would fold.
        ("SRC/lib.rs", ErrorCode::NoEntry),
        ("src/LIB.RS", ErrorCode::NoEntry),
    ] {
        assert_eq!(guest.open_error(path), Some(expected), "open `{path}`");
        assert_eq!(guest.stat_type(&root, path).err(), Some(expected), "stat `{path}`");
    }

    // A descriptor for a subdirectory is a root of its own: `..` cannot climb
    // out of it, even to a directory that is itself visible.
    assert_eq!(guest.stat_type(&src, "..").err(), Some(ErrorCode::NotPermitted));
    assert_eq!(
        guest.stat_type(&src, "../src/lib.rs").err(),
        Some(ErrorCode::NotPermitted)
    );

    // Paths that stay inside resolve as usual.
    for path in ["src/lib.rs", "./src//lib.rs", "src/../src/lib.rs", "src/./lib.rs"] {
        assert_eq!(guest.open_error(path), None, "open `{path}`");
    }
    assert_eq!(guest.stat_type(&root, "."), Ok(DescriptorType::Directory));
    assert_eq!(guest.stat_type(&root, "src/"), Ok(DescriptorType::Directory));
    assert_eq!(guest.stat_type(&src, "./lib.rs"), Ok(DescriptorType::RegularFile));
}

#[test]
fn descriptors_the_view_did_not_hand_out_are_refused() {
    let (dir, tree) = checkout();
    let mut guest = Guest::over(view_for(&dir, &tree, &["src/lib.rs"], AccessScope::ModifiedOnly));

    // The host's private handle on the unfiltered checkout root is not one the
    // guest was given, so it cannot be used as the base of any call.
    let host_root = guest.wasi.host_root().expect("a view has a host root");
    assert_eq!(
        guest.open(&host_root, "README.md").err(),
        Some(ErrorCode::BadDescriptor)
    );
    assert_eq!(
        guest.stat_type(&host_root, "README.md").err(),
        Some(ErrorCode::BadDescriptor)
    );
    assert_eq!(guest.list(&host_root).err(), Some(ErrorCode::BadDescriptor));
    assert_eq!(guest.read_fd(&host_root).err(), Some(ErrorCode::BadDescriptor));
    let stat = guest.call(|fs| wasi_fs::HostDescriptor::stat(fs, borrowed(&host_root)));
    assert_eq!(stat.err(), Some(ErrorCode::BadDescriptor));

    // A descriptor stops being usable once the guest closes it.
    let root = guest.root();
    let file = guest.open(&root, "src/lib.rs").expect("open");
    let stale = borrowed(&file);
    guest.close(file);
    assert_eq!(guest.read_fd(&stale).err(), Some(ErrorCode::BadDescriptor));
}

// --- Symlinks ---

#[cfg(unix)]
#[test]
fn in_tree_symlinks_are_exposed_as_the_files_they_resolve_to() {
    use std::os::unix::fs::symlink;

    let (dir, tree) = checkout();
    symlink("docs/guide.md", dir.path().join("link.md")).expect("file symlink");
    symlink("docs", dir.path().join("dirlink")).expect("directory symlink");
    let ceiling = HostCeiling::new(dir.path());
    let scope = AccessScope::ExplicitFiles(vec![PathBuf::from("link.md"), PathBuf::from("dirlink/deep/notes.md")]);

    let sandbox = create_sandbox(&changeset(&[]), scope.clone(), &tree, &ceiling).expect("materialise");
    let mut guest = Guest::over(view_for(&dir, &tree, &[], scope));
    let root = guest.root();

    assert_eq!(guest.walk(), files_on_disk(sandbox.root.path()));
    assert_eq!(
        guest.read("link.md").expect("read through link"),
        b"contents of docs/guide.md\n"
    );
    assert_eq!(
        guest
            .read("dirlink/deep/notes.md")
            .expect("read beneath a linked directory"),
        b"contents of docs/deep/notes.md\n"
    );

    // Nothing visible is a link, so there is no link for the guest to follow
    // or to read the target of.
    assert_eq!(guest.stat_type(&root, "link.md"), Ok(DescriptorType::RegularFile));
    assert_eq!(guest.stat_type(&root, "dirlink"), Ok(DescriptorType::Directory));
    let (at, path) = (guest.root(), "link.md".to_owned());
    let target = guest.call(|fs| wasi_fs::HostDescriptor::readlink_at(fs, at, path));
    assert_eq!(target.err(), Some(ErrorCode::Invalid));
}

#[cfg(unix)]
#[test]
fn symlinks_leaving_the_checkout_are_never_served() {
    use std::os::unix::fs::symlink;

    let (dir, tree) = checkout();
    let outside = tempdir().expect("outside dir");
    fs::write(outside.path().join("secret.txt"), "outside the checkout\n").expect("write outside file");
    symlink(outside.path().join("secret.txt"), dir.path().join("escape.txt")).expect("escaping file symlink");
    symlink(outside.path(), dir.path().join("escape-dir")).expect("escaping directory symlink");
    symlink("nowhere", dir.path().join("dangling.txt")).expect("dangling symlink");

    // Scope resolution already drops them, as it does for a sandbox…
    let changed = ["escape.txt", "escape-dir/secret.txt", "dangling.txt", "README.md"];
    for scope in [AccessScope::ModifiedOnly, AccessScope::WholeRepo] {
        let mut guest = Guest::over(view_for(&dir, &tree, &changed, scope.clone()));
        for link in ["escape.txt", "escape-dir", "escape-dir/secret.txt", "dangling.txt"] {
            assert_eq!(
                guest.open_error(link),
                Some(ErrorCode::NoEntry),
                "{scope:?}: open {link}"
            );
        }
        assert!(
            guest.walk().values().all(|bytes| bytes != b"outside the checkout\n"),
            "{scope:?}: content from outside the checkout must not be readable"
        );
    }

    // …and if one reaches the index anyway, building the view fails rather
    // than exposing it, with the error sandbox materialisation reports.
    let allowlist = [PathBuf::from("README.md"), PathBuf::from("escape.txt")];
    let view_err = RepoView::build(&allowlist, dir.path(), &tree)
        .err()
        .expect("an escaping symlink must fail the view");
    let sandbox_err = materialize_allowlist(
        &allowlist,
        "test",
        &tree,
        &HostCeiling::new(dir.path()),
        CopyMode::PreferHardlink,
    )
    .expect_err("an escaping symlink fails materialisation too");
    assert_eq!(format!("{view_err:#}"), format!("{sandbox_err:#}"));
    assert!(
        format!("{view_err:#}").contains("symlink escapes source tree root"),
        "unexpected error: {view_err:#}"
    );

    // The same holds for a file beneath a directory link that leaves the
    // checkout: the view never reaches through the link.
    let allowlist = [PathBuf::from("escape-dir/secret.txt")];
    let view_err = RepoView::build(&allowlist, dir.path(), &tree)
        .err()
        .expect("a path through an escaping directory symlink must fail the view");
    assert!(
        format!("{view_err:#}").contains("symlink escapes source tree root"),
        "unexpected error: {view_err:#}"
    );
}

/// After the index is built, replacing an indexed ancestor with an in-tree
/// symlink to an excluded directory must not let open, stat or metadata-hash
/// reach the excluded file. The materialised sandbox froze the link population
/// before execution; the checkout view has to refuse the follow instead.
#[cfg(unix)]
#[test]
fn a_symlink_swapped_in_for_an_indexed_directory_is_not_followed() {
    use std::os::unix::fs::symlink;

    let (dir, tree) = checkout();
    write(dir.path(), "ignored/lib.rs", "must stay hidden: ignored/lib.rs\n");
    let view = view_for(&dir, &tree, &["src/lib.rs"], AccessScope::ModifiedOnly);

    fs::rename(dir.path().join("src"), dir.path().join("src-real")).expect("move src aside");
    symlink("ignored", dir.path().join("src")).expect("src -> ignored");

    let mut guest = Guest::over(view);
    let root = guest.root();

    if let Ok(bytes) = guest.read("src/lib.rs") {
        panic!(
            "open/read followed the swapped-in symlink and returned {} bytes",
            bytes.len()
        );
    }
    assert!(
        guest.stat_type(&root, "src/lib.rs").is_err(),
        "stat must not follow the swapped-in symlink"
    );
    let (dir_fd, path) = (guest.root(), "src/lib.rs".to_owned());
    let hash = guest.call(|fs| wasi_fs::HostDescriptor::metadata_hash_at(fs, dir_fd, PathFlags::empty(), path));
    assert!(hash.is_err(), "metadata-hash must not follow the swapped-in symlink");
    assert_eq!(
        fs::read(dir.path().join("ignored/lib.rs")).expect("excluded file still on disk"),
        b"must stay hidden: ignored/lib.rs\n"
    );
}

// --- Paths that cannot be exposed ---

#[test]
fn a_directory_in_the_allowlist_fails_like_materialisation_does() {
    let (dir, tree) = checkout();
    let allowlist = [PathBuf::from("README.md"), PathBuf::from("src")];

    let view_err = RepoView::build(&allowlist, dir.path(), &tree)
        .err()
        .expect("a directory cannot be exposed as a file");
    let sandbox_err = materialize_allowlist(
        &allowlist,
        "test",
        &tree,
        &HostCeiling::new(dir.path()),
        CopyMode::PreferHardlink,
    )
    .expect_err("a directory cannot be materialised as a file");

    assert_eq!(format!("{view_err:#}"), format!("{sandbox_err:#}"));
    assert!(
        format!("{view_err:#}").starts_with("failed to populate sandbox file src"),
        "unexpected error: {view_err:#}"
    );
}

#[test]
fn files_that_vanish_before_indexing_are_skipped() {
    let (dir, tree) = checkout();
    let allowlist = [
        PathBuf::from("README.md"),
        PathBuf::from("gone.txt"),
        PathBuf::from("gone/with/its/directory.txt"),
    ];

    let ViewBuild::Ready(view) = RepoView::build(&allowlist, dir.path(), &tree).expect("build view") else {
        panic!("missing files must not force materialisation");
    };
    let mut guest = Guest::over(view);
    let root = guest.root();

    assert_eq!(guest.names(&root), ["README.md"]);
    assert_eq!(guest.open_error("gone.txt"), Some(ErrorCode::NoEntry));
    assert_eq!(guest.open_error("gone"), Some(ErrorCode::NoEntry));
}

// --- Stale sandbox sweep on the view path ---

#[test]
fn a_view_run_sweeps_stale_sandbox_directories_once() {
    let base = tempdir().expect("create cache dir");
    let stale_first = base.path().join("clsandbox-stale-first");
    let fresh = base.path().join("clsandbox-fresh");
    fs::create_dir(&stale_first).expect("create stale sandbox dir");
    fs::create_dir(&fresh).expect("create fresh sandbox dir");

    let old_time = filetime::FileTime::from_system_time(SystemTime::now() - Duration::from_secs(48 * 60 * 60));
    filetime::set_file_mtime(&stale_first, old_time).expect("age the stale sandbox");

    let (dir, tree) = checkout();
    let ceiling = HostCeiling::new(dir.path());
    let cs = changeset(&["README.md"]);
    let gate = Once::new();
    let sweep_lookups = AtomicUsize::new(0);

    let first = prepare_check_filesystem_with_sweep(&cs, AccessScope::ModifiedOnly, &tree, &ceiling, || {
        sweep_stale_sandbox_cache_with(&gate, || {
            sweep_lookups.fetch_add(1, Ordering::Relaxed);
            Some(base.path().to_path_buf())
        });
    })
    .expect("first view preparation");
    assert!(matches!(first, CheckFilesystem::View(_)));
    assert_eq!(sweep_lookups.load(Ordering::Relaxed), 1);
    assert!(
        !stale_first.exists(),
        "first view run must sweep stale clsandbox directories"
    );
    assert!(fresh.exists(), "a view run must keep fresh clsandbox directories");

    // A second stale directory appearing after the initial sweep must not be
    // touched by subsequent view preparations sharing the same Once gate.
    let stale_second = base.path().join("clsandbox-stale-second");
    fs::create_dir(&stale_second).expect("create second stale sandbox dir");
    filetime::set_file_mtime(&stale_second, old_time).expect("age the second stale sandbox");

    let second = prepare_check_filesystem_with_sweep(&cs, AccessScope::ModifiedOnly, &tree, &ceiling, || {
        sweep_stale_sandbox_cache_with(&gate, || {
            sweep_lookups.fetch_add(1, Ordering::Relaxed);
            Some(base.path().to_path_buf())
        });
    })
    .expect("second view preparation");
    assert!(matches!(second, CheckFilesystem::View(_)));
    assert_eq!(
        sweep_lookups.load(Ordering::Relaxed),
        1,
        "subsequent view runs must not repeat the stale-sandbox sweep"
    );
    assert!(stale_second.exists(), "second view run must not re-sweep the cache dir");
}

// --- Source trees that are not the checkout on disk ---

/// A source tree whose content exists only in memory.
struct MemoryTree(BTreeMap<PathBuf, Vec<u8>>);

impl SourceTree for MemoryTree {
    fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        self.0
            .get(path)
            .cloned()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound).into())
    }

    fn exists(&self, path: &Path) -> bool {
        self.0.contains_key(path)
    }

    fn list_dir(&self, _path: &Path) -> Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    fn glob(&self, _pattern: &str) -> Result<Vec<PathBuf>> {
        Ok(self.0.keys().cloned().collect())
    }
}

#[test]
fn a_source_tree_that_is_not_on_disk_is_materialised() {
    let ceiling = tempdir().expect("ceiling dir");
    let tree = MemoryTree(BTreeMap::from([
        (PathBuf::from("src/virtual.rs"), b"fn in_memory() {}".to_vec()),
        (PathBuf::from("README.md"), b"# in memory".to_vec()),
    ]));

    let filesystem = prepare_check_filesystem(
        &changeset(&[]),
        AccessScope::WholeRepo,
        &tree,
        &HostCeiling::new(ceiling.path()),
    )
    .expect("prepare check filesystem");

    let CheckFilesystem::Materialized(sandbox) = filesystem else {
        panic!("a view cannot serve content that is not in the checkout");
    };
    assert_eq!(
        files_on_disk(sandbox.root.path()),
        BTreeMap::from([
            (PathBuf::from("README.md"), b"# in memory".to_vec()),
            (PathBuf::from("src/virtual.rs"), b"fn in_memory() {}".to_vec()),
        ])
    );
}

/// Overlay extra in-memory files on a disk-backed checkout. Used to prove the
/// not-on-disk fallback names the virtual file, not an on-disk file the
/// parallel pass skipped after the first `NotOnDisk`.
struct OverlayTree {
    disk: LocalSourceTree,
    extra: BTreeMap<PathBuf, Vec<u8>>,
}

impl SourceTree for OverlayTree {
    fn read_file(&self, path: &Path) -> Result<Vec<u8>> {
        if let Some(bytes) = self.extra.get(path) {
            return Ok(bytes.clone());
        }
        self.disk.read_file(path)
    }

    fn exists(&self, path: &Path) -> bool {
        self.extra.contains_key(path) || self.disk.exists(path)
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<PathBuf>> {
        self.disk.list_dir(path)
    }

    fn glob(&self, pattern: &str) -> Result<Vec<PathBuf>> {
        let mut paths = self.disk.glob(pattern)?;
        for extra in self.extra.keys() {
            if !paths.iter().any(|p| p == extra) {
                paths.push(extra.clone());
            }
        }
        paths.sort();
        Ok(paths)
    }
}

#[test]
fn not_on_disk_fallback_reason_names_the_offending_path() {
    let (dir, disk) = checkout();
    // `zz-virtual.rs` sorts after every on-disk tracked path. Drive the
    // classifier in reverse order so `zz-virtual.rs` trips `not_on_disk` first
    // and every earlier on-disk entry deterministically lands in
    // `FileState::Skipped` (without relying on rayon thread scheduling).
    let tree = OverlayTree {
        disk,
        extra: BTreeMap::from([(PathBuf::from("zz-virtual.rs"), b"fn virtual() {}".to_vec())]),
    };
    let mut allowlist: Vec<PathBuf> = TRACKED.iter().map(PathBuf::from).collect();
    allowlist.push(PathBuf::from("zz-virtual.rs"));

    let mut saw_earlier_skipped = false;
    let built = RepoView::build_with_classifier(&allowlist, dir.path(), |root, paths, guest_paths, dirs| {
        let not_on_disk = AtomicBool::new(false);
        let mut states: Vec<Result<FileState>> = paths
            .iter()
            .zip(guest_paths.iter())
            .rev()
            .map(|(path, guest_path)| classify_one(root, path, guest_path, dirs, &tree, &not_on_disk))
            .collect();
        states.reverse();
        saw_earlier_skipped = matches!(states.first(), Some(Ok(FileState::Skipped)));
        assert!(
            matches!(states.last(), Some(Ok(FileState::NotOnDisk))),
            "the virtual entry must be classified as NotOnDisk"
        );
        states
    })
    .expect("build with deterministic classifier");
    assert!(
        saw_earlier_skipped,
        "an earlier on-disk entry must have been skipped after NotOnDisk"
    );
    let ViewBuild::NotDiskBacked(reason) = built else {
        panic!("a tree with content not in the checkout must fall back, not build a view");
    };
    assert!(
        reason.contains("zz-virtual.rs"),
        "reason must name the file that is not on disk, got: {reason}"
    );
    assert!(
        !reason.contains(TRACKED[0]),
        "reason must not name an earlier skipped on-disk file, got: {reason}"
    );

    // Also exercise the real parallel `RepoView::build` path end-to-end.
    let parallel_built = RepoView::build(&allowlist, dir.path(), &tree).expect("parallel build");
    let ViewBuild::NotDiskBacked(parallel_reason) = parallel_built else {
        panic!("a tree with content not in the checkout must fall back, not build a view");
    };
    assert!(
        parallel_reason.contains("zz-virtual.rs"),
        "parallel reason must name the file that is not on disk, got: {parallel_reason}"
    );
    assert!(
        !parallel_reason.contains("README.md"),
        "parallel reason must not name an on-disk file, got: {parallel_reason}"
    );
}

#[test]
fn a_checkout_root_that_is_not_a_directory_cannot_back_a_view() {
    let dir = tempdir().expect("temp dir");
    let tree = MemoryTree(BTreeMap::from([(PathBuf::from("a.txt"), b"a".to_vec())]));
    let missing_root = dir.path().join("no-such-checkout");

    let built = RepoView::build(&[PathBuf::from("a.txt")], &missing_root, &tree).expect("build");
    assert!(matches!(built, ViewBuild::NotDiskBacked(_)));
}

#[cfg(unix)]
#[test]
fn a_path_wasi_cannot_name_is_left_to_materialisation() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let (dir, tree) = checkout();
    let not_utf8 = PathBuf::from(OsStr::from_bytes(b"docs/\xff.md"));

    let built = RepoView::build(&[PathBuf::from("README.md"), not_utf8], dir.path(), &tree).expect("build");
    assert!(matches!(built, ViewBuild::NotDiskBacked(_)));
}
