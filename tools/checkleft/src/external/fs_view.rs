//! A read-only, allowlist-filtered view of the real checkout for component
//! checks.
//!
//! A component check reads files through plain `std::fs`, and the host decides
//! which files exist for it. Materialising a per-invocation sandbox directory
//! would cost one link, one unlink and one filesystem event per allowlisted
//! file on every run; this module serves the same allowlist without creating
//! anything on disk.
//!
//! [`RepoView`] is an in-memory index of exactly the files the allowlist grants,
//! and the WASI filesystem host in [`host`] resolves every guest path against
//! that index before the real checkout is touched. The guarantees a
//! materialised sandbox gives are kept, by different means:
//!
//! - **Same file set.** The allowlist comes from the same
//!   [`resolve_allowlist`] the sandbox uses (gitignore-honouring glob, `.jj` and
//!   `.git` internals excluded, tracked-but-ignored overlay). A path that is not
//!   in the index does not exist for the guest: it cannot be opened, stat'ed, or
//!   listed, even though the file is physically present in the checkout.
//! - **No writes to the checkout.** Every mutating WASI filesystem call is
//!   refused before it reaches the host filesystem, and the checkout is
//!   additionally preopened with read-only permissions, so the denial does not
//!   depend on either layer alone.
//! - **No escape.** Guest paths are resolved lexically against the index. The
//!   host then walks the stored root-relative path one component at a time
//!   without following symlinks, from a capability handle on the checkout root
//!   the guest never holds. A directory replaced by a symlink after the index
//!   is built is refused rather than traversed.
//!
//! A view can only describe files that exist under the checkout root. A
//! [`SourceTree`] that serves content from somewhere else (an in-memory or
//! VCS-backed tree) is detected while the index is built and gets a
//! materialised sandbox; see [`prepare_check_filesystem`].

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use rayon::prelude::*;
use tracing::{debug, info};
use wasmtime_wasi::p2::bindings::sync::filesystem::types::DescriptorType;

use crate::input::{ChangeSet, SourceTree};

use super::sandbox::{
    AccessScope, CopyMode, HostCeiling, SandboxResult, materialize_allowlist, resolve_allowlist, source_file_not_found,
    sweep_stale_sandbox_cache_once,
};

mod host;

#[cfg(test)]
mod tests;

pub(super) use host::{FilteredFsView, GuestWasi, shadow_wasi_filesystem};

/// Index of the root directory node in [`RepoView::nodes`].
const ROOT: u32 = 0;

/// The filesystem a read-only component check runs against.
pub(super) enum CheckFilesystem {
    /// The real checkout, filtered to the allowlist. Nothing exists on disk for
    /// this variant, so there is nothing to populate and nothing to tear down.
    View(RepoView),
    /// A materialised sandbox directory, for source trees whose content does not
    /// live under the checkout root. Dropping it removes the directory.
    Materialized(SandboxResult),
}

/// Resolve `scope` to its allowlist and decide how a read-only check sees it.
///
/// A source tree backed by files under `ceiling` gets a [`RepoView`]: no
/// directory is created, no file is linked or copied, and nothing is deleted
/// afterwards. Any other source tree gets the materialised sandbox it always
/// had. Both expose the same allowlist.
///
/// Fails — never degrades to an unfiltered or empty filesystem — when the
/// allowlist cannot be resolved or a file in it cannot be exposed.
pub(super) fn prepare_check_filesystem(
    changeset: &ChangeSet,
    scope: AccessScope,
    source_tree: &dyn SourceTree,
    ceiling: &HostCeiling,
) -> Result<CheckFilesystem> {
    prepare_check_filesystem_with_sweep(changeset, scope, source_tree, ceiling, sweep_stale_sandbox_cache_once)
}

fn prepare_check_filesystem_with_sweep(
    changeset: &ChangeSet,
    scope: AccessScope,
    source_tree: &dyn SourceTree,
    ceiling: &HostCeiling,
    sweep: impl FnOnce(),
) -> Result<CheckFilesystem> {
    // Read-only runs never materialise, so they would otherwise skip the sweep
    // inside `materialize_allowlist`. The default sweep is guarded by a
    // process-wide `Once` so repeated view preparations do not re-scan the
    // cache directory.
    sweep();

    let scope_label = scope.label();
    let allowlist = resolve_allowlist(changeset, &scope, source_tree)?;

    let build_start = Instant::now();
    match RepoView::build(&allowlist, ceiling.path(), source_tree)? {
        ViewBuild::Ready(view) => {
            info!(
                scope = scope_label,
                files = view.file_count,
                dirs = view.nodes.len() - view.file_count,
                elapsed_ms = build_start.elapsed().as_millis(),
                "checkout view prepared"
            );
            Ok(CheckFilesystem::View(view))
        }
        ViewBuild::NotDiskBacked(reason) => {
            info!(
                scope = scope_label,
                reason, "source tree is not served from the checkout; materialising a sandbox"
            );
            materialize_allowlist(&allowlist, scope_label, source_tree, ceiling, CopyMode::PreferHardlink)
                .map(CheckFilesystem::Materialized)
        }
    }
}

/// Outcome of trying to index an allowlist against the checkout.
pub(super) enum ViewBuild {
    Ready(RepoView),
    /// The allowlist names content that is not a file under the checkout root;
    /// the string says which and why. The caller materialises a sandbox instead.
    NotDiskBacked(String),
}

/// An in-memory index of the checkout files a check may read.
///
/// The index is a tree keyed by guest-visible path. Each node records the path
/// the real object has under the checkout root with every symlink already
/// resolved. Serving a guest request walks that stored path one component at a
/// time without following links, so a later swap of an ancestor for a symlink
/// cannot change which file is read.
pub(super) struct RepoView {
    /// Canonical checkout root; the only directory the WASI host preopens.
    root: PathBuf,
    nodes: Vec<Node>,
    file_count: usize,
}

struct Node {
    /// Root-relative, `/`-separated, symlink-free path of the real object. `"."`
    /// for the root itself.
    host_path: String,
    kind: NodeKind,
}

enum NodeKind {
    /// Child name → node index. Only ancestors of visible files become
    /// directory nodes, which matches the directories a materialised sandbox
    /// contains.
    Dir(BTreeMap<String, u32>),
    File(DescriptorType),
}

/// Why a guest path does not name a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LookupError {
    /// Nothing visible has this name.
    NoEntry,
    /// A non-final component names a file, or a file was named with a trailing
    /// slash.
    NotDirectory,
    /// The path is absolute or climbs above the directory it is relative to.
    NotPermitted,
}

/// How a directory on the way to an allowlisted file maps onto the checkout.
enum DirState {
    /// A real directory reached without crossing a symlink; its host path is its
    /// guest path.
    Plain,
    /// Reached through a symlink that stays inside the checkout; holds the
    /// canonical root-relative path.
    Redirected(String),
    /// Missing, not a directory, or resolving outside the checkout.
    Unresolvable,
}

/// How one allowlisted path is exposed.
enum FileState {
    Visible {
        host_path: String,
        file_type: DescriptorType,
    },
    /// The file disappeared between enumeration and indexing. Tolerated, as the
    /// materialised sandbox tolerates it: the path is simply absent.
    Vanished,
    /// The source tree has this content but the checkout does not hold it as a
    /// file, so a view cannot serve it.
    NotOnDisk,
    /// The parallel pass already found a [`Self::NotOnDisk`] file, so this path
    /// was not classified. Distinct from `NotOnDisk` so the fallback reason
    /// names a path that was actually checked.
    Skipped,
}

impl RepoView {
    /// Index `allowlist` against the checkout rooted at `ceiling`.
    ///
    /// `allowlist` must already be validated repo-relative paths (the output of
    /// [`resolve_allowlist`]). A path is exposed straight from disk when it is a
    /// non-directory object reached without leaving the checkout; a symlink is
    /// exposed as the regular file it resolves to, provided that file is inside
    /// the checkout. Anything else is put to the [`SourceTree`], which is what
    /// sandbox materialisation does for a path it cannot hardlink, so the
    /// outcome is the same in every case: a missing file is skipped, a path the
    /// tree refuses (an escaping symlink, a directory) fails the build, and a
    /// tree that produces content the checkout does not hold is reported as
    /// [`ViewBuild::NotDiskBacked`].
    pub(super) fn build(allowlist: &[PathBuf], ceiling: &Path, source_tree: &dyn SourceTree) -> Result<ViewBuild> {
        Self::build_with_classifier(allowlist, ceiling, |root, allowlist, guest_paths, dirs| {
            // One lstat per file, independent of every other file, so the pass runs
            // in parallel. Once a single path proves the tree is not disk-backed
            // the rest of the pass is moot.
            let not_on_disk = AtomicBool::new(false);
            allowlist
                .par_iter()
                .zip(guest_paths.par_iter())
                .map(|(path, guest_path)| classify_one(root, path, guest_path, dirs, source_tree, &not_on_disk))
                .collect()
        })
    }

    fn build_with_classifier(
        allowlist: &[PathBuf],
        ceiling: &Path,
        classify: impl FnOnce(&Path, &[PathBuf], &[String], &HashMap<&str, DirState>) -> Vec<Result<FileState>>,
    ) -> Result<ViewBuild> {
        let root = match ceiling.canonicalize() {
            Ok(root) if root.is_dir() => root,
            _ => {
                return Ok(ViewBuild::NotDiskBacked(format!(
                    "checkout root `{}` is not a directory on disk",
                    ceiling.display()
                )));
            }
        };

        let mut guest_paths = Vec::with_capacity(allowlist.len());
        for path in allowlist {
            let Some(guest_path) = wasi_path(path) else {
                return Ok(ViewBuild::NotDiskBacked(format!(
                    "`{}` cannot be named by a WASI path",
                    path.display()
                )));
            };
            guest_paths.push(guest_path);
        }

        let dirs = resolve_dirs(&root, &guest_paths);
        let states = classify(&root, allowlist, &guest_paths, &dirs);

        // A tree that is not disk-backed is handed to sandbox materialisation
        // before any per-file error is reported: materialisation is the
        // authority for such a tree and surfaces those errors itself.
        if let Some(position) = states.iter().position(|s| matches!(s, Ok(FileState::NotOnDisk))) {
            return Ok(ViewBuild::NotDiskBacked(format!(
                "`{}` is not a file under the checkout root",
                allowlist[position].display()
            )));
        }

        let mut view = RepoView {
            root,
            nodes: vec![Node {
                host_path: ".".to_owned(),
                kind: NodeKind::Dir(BTreeMap::new()),
            }],
            file_count: 0,
        };
        for ((path, guest_path), state) in allowlist.iter().zip(&guest_paths).zip(states) {
            match state.with_context(|| format!("failed to populate sandbox file {}", path.display()))? {
                FileState::Visible { host_path, file_type } => {
                    view.insert_file(guest_path, host_path, file_type, &dirs)?;
                }
                FileState::Vanished => {
                    debug!(path = %path.display(), "allowlisted file vanished before it could be exposed");
                }
                FileState::NotOnDisk | FileState::Skipped => unreachable!("handled before the index is built"),
            }
        }
        Ok(ViewBuild::Ready(view))
    }

    /// Canonical checkout root the view is relative to.
    fn root_dir(&self) -> &Path {
        &self.root
    }

    /// Path of `node`'s real object, relative to [`Self::root_dir`].
    fn host_path(&self, node: u32) -> &str {
        &self.nodes[node as usize].host_path
    }

    /// Resolve the guest path `path` relative to the directory node `base`.
    ///
    /// Resolution is purely lexical and exact (case-sensitive on every
    /// platform): `.` and empty components are skipped, `..` steps back up but
    /// never above `base`, and every other component must be a visible child.
    fn lookup(&self, base: u32, path: &str) -> std::result::Result<u32, LookupError> {
        if path.is_empty() {
            return Err(LookupError::NoEntry);
        }
        if path.starts_with('/') {
            return Err(LookupError::NotPermitted);
        }

        let mut trail = vec![base];
        for component in path.split('/') {
            if component.is_empty() {
                continue;
            }
            let current = trail[trail.len() - 1];
            let NodeKind::Dir(children) = &self.nodes[current as usize].kind else {
                return Err(LookupError::NotDirectory);
            };
            match component {
                "." => {}
                ".." => {
                    if trail.len() == 1 {
                        return Err(LookupError::NotPermitted);
                    }
                    trail.pop();
                }
                name => trail.push(*children.get(name).ok_or(LookupError::NoEntry)?),
            }
        }

        let node = trail[trail.len() - 1];
        if path.ends_with('/') && !self.is_dir(node) {
            return Err(LookupError::NotDirectory);
        }
        Ok(node)
    }

    fn is_dir(&self, node: u32) -> bool {
        matches!(self.nodes[node as usize].kind, NodeKind::Dir(_))
    }

    /// The visible children of the directory `node`, sorted by name. `None` when
    /// `node` is a file.
    fn entries(&self, node: u32) -> Option<Vec<(String, DescriptorType)>> {
        let NodeKind::Dir(children) = &self.nodes[node as usize].kind else {
            return None;
        };
        Some(
            children
                .iter()
                .map(|(name, child)| {
                    let entry_type = match &self.nodes[*child as usize].kind {
                        NodeKind::Dir(_) => DescriptorType::Directory,
                        NodeKind::File(file_type) => *file_type,
                    };
                    (name.clone(), entry_type)
                })
                .collect(),
        )
    }

    fn insert_file(
        &mut self,
        guest_path: &str,
        host_path: String,
        file_type: DescriptorType,
        dirs: &HashMap<&str, DirState>,
    ) -> Result<()> {
        let (parent_path, name) = match guest_path.rsplit_once('/') {
            Some((parent_path, name)) => (Some(parent_path), name),
            None => (None, guest_path),
        };

        let mut node = ROOT;
        if let Some(parent_path) = parent_path {
            let mut name_start = 0;
            let ends = parent_path
                .match_indices('/')
                .map(|(index, _)| index)
                .chain([parent_path.len()]);
            for end in ends {
                let dir_path = &parent_path[..end];
                let dir_host_path = match dirs.get(dir_path) {
                    Some(DirState::Plain) => dir_path,
                    Some(DirState::Redirected(host_path)) => host_path.as_str(),
                    Some(DirState::Unresolvable) | None => {
                        bail!("internal error: `{guest_path}` is visible but its directory `{dir_path}` is not")
                    }
                };
                node = self.child_dir(node, &parent_path[name_start..end], dir_host_path, guest_path)?;
                name_start = end + 1;
            }
        }

        match self.child(node, name) {
            // The same path listed twice names the same file.
            Some(existing) if !self.is_dir(existing) => Ok(()),
            Some(_) => bail!("`{guest_path}` is allowlisted both as a file and as a directory"),
            None => {
                self.add_child(
                    node,
                    name,
                    Node {
                        host_path,
                        kind: NodeKind::File(file_type),
                    },
                );
                self.file_count += 1;
                Ok(())
            }
        }
    }

    fn child_dir(&mut self, parent: u32, name: &str, host_path: &str, guest_path: &str) -> Result<u32> {
        match self.child(parent, name) {
            Some(existing) if self.is_dir(existing) => Ok(existing),
            Some(_) => bail!("`{guest_path}` passes through `{name}`, which is allowlisted as a file"),
            None => Ok(self.add_child(
                parent,
                name,
                Node {
                    host_path: host_path.to_owned(),
                    kind: NodeKind::Dir(BTreeMap::new()),
                },
            )),
        }
    }

    fn child(&self, parent: u32, name: &str) -> Option<u32> {
        match &self.nodes[parent as usize].kind {
            NodeKind::Dir(children) => children.get(name).copied(),
            NodeKind::File(_) => None,
        }
    }

    fn add_child(&mut self, parent: u32, name: &str, node: Node) -> u32 {
        let index = u32::try_from(self.nodes.len()).expect("a checkout view holds fewer than 2^32 entries");
        self.nodes.push(node);
        if let NodeKind::Dir(children) = &mut self.nodes[parent as usize].kind {
            children.insert(name.to_owned(), index);
        }
        index
    }
}

/// Render a validated repo-relative path as a `/`-separated WASI path.
///
/// `None` when the path is empty or has a component WASI cannot express (WASI
/// paths are UTF-8 strings).
fn wasi_path(path: &Path) -> Option<String> {
    let mut rendered = String::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => {
                if !rendered.is_empty() {
                    rendered.push('/');
                }
                rendered.push_str(part.to_str()?);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!rendered.is_empty()).then_some(rendered)
}

/// Decide, for every directory on the way to an allowlisted path, where it
/// really is. Parents are settled before their children.
fn resolve_dirs<'a>(root: &Path, guest_paths: &'a [String]) -> HashMap<&'a str, DirState> {
    // A directory path is a strict prefix of every path beneath it, so the
    // lexicographic order of a `BTreeSet` visits parents first.
    let mut ordered: BTreeSet<&str> = BTreeSet::new();
    for guest_path in guest_paths {
        for (index, _) in guest_path.match_indices('/') {
            ordered.insert(&guest_path[..index]);
        }
    }

    let mut dirs: HashMap<&str, DirState> = HashMap::with_capacity(ordered.len());
    for dir in ordered {
        let state = match parent_state(dir, &dirs) {
            DirState::Unresolvable => DirState::Unresolvable,
            // Every ancestor is a real directory, so one lstat settles whether
            // this component is one too.
            DirState::Plain if fs::symlink_metadata(root.join(dir)).is_ok_and(|meta| meta.is_dir()) => DirState::Plain,
            DirState::Plain | DirState::Redirected(_) => match canonical_within(root, dir) {
                Some((host_path, canonical)) if canonical.is_dir() => DirState::Redirected(host_path),
                _ => DirState::Unresolvable,
            },
        };
        dirs.insert(dir, state);
    }
    dirs
}

/// State of the directory containing `guest_path`; top-level entries live in
/// the checkout root, which is a real directory by construction.
fn parent_state<'d>(guest_path: &str, dirs: &'d HashMap<&str, DirState>) -> &'d DirState {
    match guest_path.rsplit_once('/') {
        Some((parent, _)) => dirs.get(parent).unwrap_or(&DirState::Unresolvable),
        None => &DirState::Plain,
    }
}

/// Canonicalise `root/guest_path` and return it as a root-relative host path,
/// or `None` when it does not resolve or resolves outside `root`.
fn canonical_within(root: &Path, guest_path: &str) -> Option<(String, PathBuf)> {
    let canonical = fs::canonicalize(root.join(guest_path)).ok()?;
    let relative = canonical.strip_prefix(root).ok()?;
    let host_path = if relative.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        wasi_path(relative)?
    };
    Some((host_path, canonical))
}

fn classify_one(
    root: &Path,
    path: &Path,
    guest_path: &str,
    dirs: &HashMap<&str, DirState>,
    source_tree: &dyn SourceTree,
    not_on_disk: &AtomicBool,
) -> Result<FileState> {
    if not_on_disk.load(Ordering::Relaxed) {
        return Ok(FileState::Skipped);
    }
    let state = classify_file(root, path, guest_path, dirs, source_tree);
    if matches!(state, Ok(FileState::NotOnDisk)) {
        not_on_disk.store(true, Ordering::Relaxed);
    }
    state
}

fn classify_file(
    root: &Path,
    path: &Path,
    guest_path: &str,
    dirs: &HashMap<&str, DirState>,
    source_tree: &dyn SourceTree,
) -> Result<FileState> {
    let through_link = || match canonical_within(root, guest_path) {
        Some((host_path, canonical)) if canonical.is_file() => Some((host_path, DescriptorType::RegularFile)),
        _ => None,
    };
    let on_disk = match parent_state(guest_path, dirs) {
        DirState::Unresolvable => None,
        DirState::Redirected(_) => through_link(),
        DirState::Plain => match fs::symlink_metadata(root.join(guest_path)) {
            Ok(meta) if meta.file_type().is_symlink() => through_link(),
            Ok(meta) if !meta.is_dir() => Some((guest_path.to_owned(), descriptor_type(meta.file_type()))),
            _ => None,
        },
    };
    if let Some((host_path, file_type)) = on_disk {
        return Ok(FileState::Visible { host_path, file_type });
    }

    // Not something the checkout holds as a file. The SourceTree decides what
    // that means, with its own containment checks applied — the same question
    // sandbox materialisation asks for a path it cannot hardlink.
    match source_tree.read_file(path) {
        Ok(_) => Ok(FileState::NotOnDisk),
        Err(err) if source_file_not_found(&err) => Ok(FileState::Vanished),
        Err(err) => Err(err.context(format!("failed to read source file {}", path.display()))),
    }
}

fn descriptor_type(file_type: fs::FileType) -> DescriptorType {
    if file_type.is_file() {
        return DescriptorType::RegularFile;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if file_type.is_fifo() {
            return DescriptorType::Fifo;
        }
        if file_type.is_socket() {
            return DescriptorType::Socket;
        }
        if file_type.is_block_device() {
            return DescriptorType::BlockDevice;
        }
        if file_type.is_char_device() {
            return DescriptorType::CharacterDevice;
        }
    }
    DescriptorType::Unknown
}
