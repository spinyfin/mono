//! Declared-files resolution for checks that read imported files (see
//! [`super::super::bundled::bundled_component_confines_declared_files`]).
//!
//! Three things differ from a plain `declared-files` check. Only paths inside
//! the check's configured scope are staged, so a file the check does not cover
//! is absent to it. The guest is asked again, with what it has been given so
//! far, until it names nothing new, which lets it follow chains of imports. And
//! each named file's base-revision content is supplied, whether or not the
//! changeset touched it.

use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};

use anyhow::Result;

use super::wit_types;
use crate::input::{SourceTree, TreeVersion};
use crate::path_scope::PathScope;

/// Repeatedly call `declare` with the files staged so far, returning every
/// in-scope path it names and adding their base content to `changeset`.
pub(super) fn resolve(
    scope: &PathScope,
    source_tree: &dyn SourceTree,
    changeset: &mut wit_types::ChangeSet,
    mut declare: impl FnMut(&[PathBuf], &wit_types::ChangeSet) -> Result<Vec<String>>,
) -> Result<Vec<PathBuf>> {
    let mut staged = BTreeSet::new();
    let mut files = Vec::new();
    loop {
        let declared = declare(&files, changeset)?;
        let fresh: Vec<PathBuf> = declared
            .into_iter()
            .map(PathBuf::from)
            .filter(|path| is_plain_relative(path) && scope.is_in_scope(path))
            .filter(|path| staged.insert(path.clone()))
            .collect();
        if fresh.is_empty() {
            return Ok(files);
        }
        for path in &fresh {
            let name = path.to_string_lossy().into_owned();
            if changeset.base_files.iter().any(|base| base.path == name) {
                continue;
            }
            // Most candidates do not exist at the base revision.
            if let Some(content) = source_tree
                .read_file_versioned(path, TreeVersion::Base)
                .ok()
                .and_then(|bytes| String::from_utf8(bytes).ok())
            {
                changeset.base_files.push(wit_types::BaseFile { path: name, content });
            }
        }
        files.extend(fresh);
    }
}

/// No `..` or root: a glob such as `api/**` also matches `api/../secret`.
fn is_plain_relative(path: &Path) -> bool {
    path.components().all(|part| matches!(part, Component::Normal(_)))
}
