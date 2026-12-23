//! Declared-files resolution for checks that read imported files (see
//! [`super::super::bundled::bundled_component_confines_declared_files`]).
//!
//! Three things differ from a plain `declared-files` check. Only paths covered
//! by the check instance's effective config are staged, so a file the check
//! does not cover (whether excluded by scope or disabled/narrowed by a nested
//! `CHECKS.yaml`) is absent to it. The guest is asked again, with what it has
//! been given so far, until it names nothing new, which lets it follow chains
//! of imports. And each named file's base-revision content is supplied, whether
//! or not the changeset touched it.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use anyhow::Result;

use super::wit_types;
use crate::input::{SourceTree, TreeVersion};
use crate::source_tree::is_base_file_missing;

pub(crate) type ImportCoverageFn = Arc<dyn Fn(&Path) -> Result<bool> + Send + Sync>;

thread_local! {
    static IMPORT_COVERAGE: RefCell<Option<ImportCoverageFn>> = const { RefCell::new(None) };
}

/// Install a per-file effective-config coverage predicate for the duration of
/// `f`, restoring the previous predicate when `f` returns or unwinds.
pub(crate) fn with_import_coverage<R>(coverage: ImportCoverageFn, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<ImportCoverageFn>);
    impl Drop for Restore {
        fn drop(&mut self) {
            IMPORT_COVERAGE.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let previous = IMPORT_COVERAGE.with(|slot| slot.borrow_mut().replace(coverage));
    let _restore = Restore(previous);
    f()
}

pub(super) fn current_import_coverage() -> Option<ImportCoverageFn> {
    IMPORT_COVERAGE.with(|slot| slot.borrow().clone())
}

/// Repeatedly call `declare` with the files staged so far, returning every
/// covered path it names and adding their base content to `changeset`.
pub(super) fn resolve(
    is_covered: impl Fn(&Path) -> Result<bool>,
    source_tree: &dyn SourceTree,
    changeset: &mut wit_types::ChangeSet,
    mut declare: impl FnMut(&[PathBuf], &wit_types::ChangeSet) -> Result<Vec<String>>,
) -> Result<Vec<PathBuf>> {
    let mut staged = BTreeSet::new();
    let mut files = Vec::new();
    loop {
        let declared = declare(&files, changeset)?;
        let mut fresh = Vec::new();
        for raw in declared {
            let path = PathBuf::from(raw);
            if !is_plain_relative(&path) || !staged.insert(path.clone()) {
                continue;
            }
            if is_covered(&path)? {
                fresh.push(path);
            }
        }
        if fresh.is_empty() {
            return Ok(files);
        }
        for path in &fresh {
            let name = path.to_string_lossy().into_owned();
            if changeset.base_files.iter().any(|base| base.path == name) {
                continue;
            }
            match source_tree.read_file_versioned(path, TreeVersion::Base) {
                Ok(bytes) => match String::from_utf8(bytes) {
                    Ok(content) => {
                        changeset.base_files.push(wit_types::BaseFile { path: name, content });
                    }
                    Err(err) => {
                        tracing::warn!(
                            path = %path.display(),
                            error = %err,
                            "base revision of imported file is not valid UTF-8; treating as unavailable"
                        );
                    }
                },
                Err(err) if is_base_file_missing(&err) => {}
                Err(err) => {
                    tracing::warn!(
                        path = %path.display(),
                        error = %err,
                        "failed to read base revision of imported file; treating as unavailable"
                    );
                }
            }
        }
        files.extend(fresh);
    }
}

/// No `..` or root: a glob such as `api/**` also matches `api/../secret`.
fn is_plain_relative(path: &Path) -> bool {
    path.components().all(|part| matches!(part, Component::Normal(_)))
}
