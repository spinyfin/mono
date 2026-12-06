//! Reject homes and qualification state that a repository build could discover.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};

// Resolve existing ancestors before appending missing components. In particular,
// a symlink followed by `..` must use filesystem semantics, not lexical cleanup.
fn resolve(path: &Path) -> anyhow::Result<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            let parent = path.parent().context("runtime path has no existing ancestor")?;
            let resolved = resolve(parent)?;
            Ok(resolved.join(path.file_name().context("invalid runtime path")?))
        }
        Err(error) => Err(error).with_context(|| format!("resolving runtime path {}", path.display())),
    }
}

/// Validate before creating anything, including when an override points into a
/// different checkout or traverses a symlink. No VCS or Bazel process is needed.
pub(crate) fn outside_checkout(path: &Path) -> anyhow::Result<()> {
    ensure!(
        path.is_absolute(),
        "runtime directory must be absolute: {}",
        path.display()
    );
    let resolved = resolve(path)?;
    for spelling in [path, resolved.as_path()] {
        for ancestor in spelling.ancestors() {
            for marker in [".git", ".jj", "MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"] {
                let marker_path = ancestor.join(marker);
                let is_checkout = match std::fs::metadata(&marker_path) {
                    Ok(metadata) => marker.starts_with('.') || metadata.is_file(),
                    Err(error) if error.kind() == ErrorKind::NotFound => false,
                    Err(error) => return Err(error).with_context(|| format!("checking {}", marker_path.display())),
                };
                ensure!(
                    !is_checkout,
                    "runtime directory {} is inside repository checkout {}; choose a directory outside the checkout",
                    path.display(),
                    ancestor.display()
                );
            }
        }
    }
    Ok(())
}

/// Also protects scratch workspaces, which need not have repository markers.
pub(crate) fn outside_workspace(path: &Path, workspace: &Path) -> anyhow::Result<()> {
    outside_checkout(path)?;
    let workspace = std::path::absolute(workspace)?;
    ensure!(
        !resolve(path)?.starts_with(resolve(&workspace)?),
        "runtime directory {} is inside worker workspace {}",
        path.display(),
        workspace.display()
    );
    Ok(())
}

#[cfg(test)]
#[path = "runtime_location_tests.rs"]
mod tests;
