//! Apply an uploaded overlay to the pinned checkout and verify the resulting
//! tree. Content is read by entry index, never from a path a manifest names.
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use capture_protocol::source::{content_digest, link_destination, validate_entries};
use capture_protocol::v1::source_entry::Change;
use capture_protocol::v1::{RegularFile, SourceManifest};
use prost::Message;
use sha2::{Digest, Sha256};

/// The verified manifest beside the content blobs.
pub const MANIFEST_FILE: &str = "manifest.pb";

/// The blob holding the content of the manifest's `index`th entry.
pub fn blob_name(index: usize) -> String {
    format!("{index}.blob")
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// Every path the manifest names.
    pub paths: BTreeSet<String>,
    /// Those whose content, mode or existence differs from before.
    pub changed: BTreeSet<String>,
}

pub fn read_manifest(source: &Path) -> Result<SourceManifest> {
    let manifest = SourceManifest::decode(&fs::read(source.join(MANIFEST_FILE))?[..])?;
    validate_entries(&manifest.entries)?;
    let base = manifest.base.as_ref().context("overlay has no base")?;
    ensure!(
        content_digest(base, &manifest.entries) == manifest.content_digest,
        "overlay digest mismatch"
    );
    Ok(manifest)
}

pub fn file_sha256(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut size = 0;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match file.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                size += read as u64;
                hash.update(&buffer[..read]);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok((size, capture_protocol::hex(&hash.finalize())))
}

fn absent(error: &io::Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(anyhow::Error::new(error).context(format!("inspect {}", path.display()))),
    }
}

/// The host refuses the name itself (ENAMETOOLONG), so nothing can exist there.
fn unnameable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|error| error.kind() == ErrorKind::InvalidFilename)
}

/// `root/path`, provided every existing parent is a real directory belonging
/// to this repository.
fn owned_target(root: &Path, path: &str) -> Result<PathBuf> {
    discard_target(root, path)?.with_context(|| {
        format!("{path}: parent is not a real directory or is inside a submodule or nested repository")
    })
}

/// None means apply cannot have written this path. Keep I/O failures distinct
/// so cleanup cannot claim success when ownership could not be inspected.
fn discard_target(root: &Path, path: &str) -> Result<Option<PathBuf>> {
    let parts: Vec<&str> = path.split('/').collect();
    let mut current = root.to_path_buf();
    for part in &parts[..parts.len() - 1] {
        current.push(part);
        let found = match metadata(&current) {
            Err(error) if unnameable(&error) => return Ok(None),
            found => found?,
        };
        let Some(found) = found else { break };
        let nested = match metadata(&current.join(".git")) {
            Err(error) if unnameable(&error) => return Ok(None),
            git => git?.is_some(),
        };
        if !found.is_dir() || nested {
            return Ok(None);
        }
    }
    Ok(Some(root.join(path)))
}

fn submodules(root: &Path) -> Result<Vec<String>> {
    let text = match fs::read_to_string(root.join(".gitmodules")) {
        Ok(text) => text,
        Err(error) if absent(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(text
        .lines()
        .filter_map(|line| line.trim().strip_prefix("path")?.trim_start().strip_prefix('='))
        .map(|path| path.trim().to_lowercase())
        .collect())
}

fn executable(metadata: &fs::Metadata) -> bool {
    metadata.permissions().mode() & 0o111 != 0
}

fn matches_file(target: &Path, file: &RegularFile) -> Result<bool> {
    let Some(found) = metadata(target)? else {
        return Ok(false);
    };
    Ok(found.is_file()
        && found.len() == file.size
        && executable(&found) == file.executable
        && file_sha256(target)?.1 == file.sha256)
}

/// Remove whatever non-directory is at `target` so new content can replace it.
fn vacate(target: &Path, path: &str) -> Result<()> {
    if let Some(found) = metadata(target)? {
        ensure!(!found.is_dir(), "{path}: a directory is in the way");
        fs::remove_file(target)?;
    }
    fs::create_dir_all(target.parent().context("overlay target parent")?)?;
    Ok(())
}

/// Follow a link's destination component by component: any link met on the way
/// must itself resolve inside the workspace. A plain missing name is allowed.
fn resolves_inside(root: &Path, destination: &str) -> Result<()> {
    let mut current = root.to_path_buf();
    for part in destination.split('/').filter(|part| !part.is_empty()) {
        current.push(part);
        let Some(found) = metadata(&current)? else { break };
        if found.is_symlink() {
            current = fs::canonicalize(&current).context("symlink chain does not resolve")?;
            ensure!(current.starts_with(root), "symlink escapes the workspace");
        }
    }
    Ok(())
}

/// Deletions first, then files, then links, so no write can travel through a
/// link the overlay created. Then re-read every entry.
pub fn apply(source: &Path, workspace: &Path, manifest: &SourceManifest) -> Result<Applied> {
    validate_entries(&manifest.entries)?;
    let root = fs::canonicalize(workspace)?;
    let modules = submodules(&root)?;
    let mut applied = Applied::default();
    for entry in &manifest.entries {
        let path = entry.path.to_lowercase();
        ensure!(
            !modules
                .iter()
                .any(|module| path == *module || path.starts_with(&format!("{module}/"))),
            "{}: submodules are unsupported",
            entry.path
        );
        applied.paths.insert(entry.path.clone());
    }

    let mut deletions: Vec<&str> = manifest
        .entries
        .iter()
        .filter(|e| matches!(e.change, Some(Change::Deleted(_))))
        .map(|e| e.path.as_str())
        .collect();
    deletions.sort_unstable_by(|a, b| b.cmp(a));
    for path in deletions {
        let target = owned_target(&root, path)?;
        let found = metadata(&target)?.with_context(|| format!("{path}: deleted path is not in the source"))?;
        ensure!(!found.is_dir(), "{path}: cannot delete a directory");
        fs::remove_file(&target)?;
        // Prune emptied directories so that one may become a file.
        for directory in target.ancestors().skip(1).take_while(|d| *d != root) {
            if fs::remove_dir(directory).is_err() {
                break;
            }
        }
        applied.changed.insert(path.to_owned());
    }

    for (index, entry) in manifest.entries.iter().enumerate() {
        let Some(Change::File(file)) = &entry.change else {
            continue;
        };
        let blob = source.join(blob_name(index));
        ensure!(
            file_sha256(&blob)? == (file.size, file.sha256.clone()),
            "{}: stored content does not match",
            entry.path
        );
        let target = owned_target(&root, &entry.path)?;
        if matches_file(&target, file)? {
            continue;
        }
        vacate(&target, &entry.path)?;
        fs::copy(&blob, &target)?;
        let mode = if file.executable { 0o755 } else { 0o644 };
        fs::set_permissions(&target, fs::Permissions::from_mode(mode))?;
        applied.changed.insert(entry.path.clone());
    }

    for entry in &manifest.entries {
        let Some(Change::SymlinkTarget(link)) = &entry.change else {
            continue;
        };
        let target = owned_target(&root, &entry.path)?;
        if fs::read_link(&target).is_ok_and(|found| found == Path::new(link)) {
            continue;
        }
        vacate(&target, &entry.path)?;
        symlink(link, &target)?;
        applied.changed.insert(entry.path.clone());
    }

    verify(&root, manifest)?;
    Ok(applied)
}

fn verify(root: &Path, manifest: &SourceManifest) -> Result<()> {
    let present: BTreeSet<&str> = manifest
        .entries
        .iter()
        .filter(|e| !matches!(e.change, Some(Change::Deleted(_))))
        .map(|e| e.path.as_str())
        .collect();
    for entry in &manifest.entries {
        let path = entry.path.as_str();
        let target = root.join(path);
        match &entry.change {
            Some(Change::Deleted(_)) => {
                // Skip a path whose parent or self now holds new content.
                let replaced = path.match_indices('/').any(|(i, _)| present.contains(&path[..i]));
                if !replaced && metadata(&target)?.is_some_and(|found| !found.is_dir()) {
                    bail!("{path}: deletion did not apply");
                }
            }
            Some(Change::File(file)) => {
                owned_target(root, path)?;
                ensure!(matches_file(&target, file)?, "{path}: applied file does not match");
            }
            Some(Change::SymlinkTarget(link)) => {
                owned_target(root, path)?;
                ensure!(
                    fs::read_link(&target)? == Path::new(link),
                    "{path}: link does not match"
                );
                let destination = link_destination(path, link).context("symlink escapes the workspace")?;
                resolves_inside(root, &destination).with_context(|| path.to_owned())?;
            }
            None => bail!("{path}: unsupported entry"),
        }
    }
    Ok(())
}

/// Check the version-control view against what was applied: nothing outside the
/// manifest may differ, and every change must be visible. A change it cannot
/// see is an ignored file, which would survive into the pool's next job, so
/// remove it before failing.
pub fn reconcile(applied: &Applied, differing: &str, workspace: &Path) -> Result<()> {
    let differing: BTreeSet<&str> = differing.lines().filter(|line| !line.is_empty()).collect();
    let hidden: Vec<&String> = applied
        .changed
        .iter()
        .filter(|path| !differing.contains(path.as_str()))
        .collect();
    for path in &hidden {
        let target = workspace.join(path);
        match fs::remove_file(&target) {
            Err(error) if !absent(&error) => return Err(error.into()),
            _ => {}
        }
        prune_empty_parents(workspace, &target);
    }
    ensure!(
        hidden.is_empty(),
        "overlay paths are ignored by the pinned source: {hidden:?}"
    );
    let extra: Vec<&&str> = differing
        .iter()
        .filter(|path| !applied.paths.contains(**path))
        .collect();
    ensure!(
        extra.is_empty(),
        "workspace differs outside the uploaded overlay: {extra:?}"
    );
    Ok(())
}

/// Remove every non-directory file or symlink written by `manifest`, pruning
/// empty parent directories up to `workspace`. Safe to repeat after a partial
/// apply or prior cleanup; ignored files that version control cannot see are
/// removed here before restoring the pinned revision.
pub fn discard_paths(workspace: &Path, manifest: &SourceManifest) -> Result<()> {
    validate_entries(&manifest.entries)?;
    let root = fs::canonicalize(workspace)?;
    for entry in &manifest.entries {
        if !matches!(entry.change, Some(Change::File(_) | Change::SymlinkTarget(_))) {
            continue;
        }
        let Some(target) = discard_target(&root, &entry.path)? else {
            continue;
        };
        let found = match metadata(&target) {
            Err(error) if unnameable(&error) => continue,
            found => found?,
        };
        if let Some(found) = found {
            if found.is_dir() {
                continue;
            }
            fs::remove_file(&target)?;
        }
        prune_empty_parents(&root, &target);
    }
    Ok(())
}

fn prune_empty_parents(root: &Path, target: &Path) {
    for directory in target.ancestors().skip(1).take_while(|d| *d != root) {
        match fs::remove_dir(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => break,
        }
    }
}
