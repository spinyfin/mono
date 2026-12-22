//! Expand file coverage when repository check configuration changes.
//!
//! The original changeset still drives diff and metadata checks. A supplemental
//! scan checks every tracked file below each changed config's directory, with
//! no changed-line filter, under the current configuration.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::Path;

use anyhow::{Context, Result};

use crate::change_detection::{ChangePlan, scenario::Scenario};
use crate::input::{ChangeKind, ChangeSet, ChangedFile};
use crate::vcs::{Vcs, VcsKind};

pub(crate) fn is_checks_config_file(path: &Path) -> bool {
    let file_name = path.file_name();
    file_name == Some(OsStr::new("CHECKS.yaml")) || file_name == Some(OsStr::new("CHECKS.toml"))
}

/// Use the resolved plan's local/CI distinction. Git's committed range does
/// not include working-tree or untracked configurations; jj's already does.
/// Reuse the VCS status parser for those paths rather than selecting a base or
/// interpreting Git output a second time here.
pub fn resolve_file_scope(vcs: &Vcs, plan: &ChangePlan, changeset: &ChangeSet) -> Result<Option<ChangeSet>> {
    let mut scope_changes = changeset.clone();
    if vcs.kind() == VcsKind::Git
        && matches!(
            plan,
            ChangePlan::Scoped {
                scenario: Scenario::Local,
                ..
            }
        )
    {
        scope_changes.changed_files.extend(
            vcs.dirty_paths()?
                .into_iter()
                .filter(|path| is_checks_config_file(path))
                .map(|path| ChangedFile {
                    path,
                    kind: ChangeKind::Modified,
                    old_path: None,
                }),
        );
    }
    expanded_file_scope(&scope_changes, || vcs.all_files_changeset())
}

/// Resolve extra file coverage lazily: ordinary diffs never enumerate the tree.
/// Both sides of a rename affect scope, as do deleted configurations (which
/// expose inherited rules). The caller supplies the changeset from its already
/// resolved change plan, so this module makes no independent base decisions.
pub fn expanded_file_scope(
    changeset: &ChangeSet,
    tracked_files: impl FnOnce() -> Result<ChangeSet>,
) -> Result<Option<ChangeSet>> {
    if changeset.whole_repo {
        return Ok(None);
    }
    let directories: BTreeSet<_> = changeset
        .changed_files
        .iter()
        .flat_map(|file| std::iter::once(file.path.as_path()).chain(file.old_path.as_deref()))
        .filter(|path| is_checks_config_file(path))
        .filter_map(Path::parent)
        .collect();
    if directories.is_empty() {
        return Ok(None);
    }
    let tracked = tracked_files().context("cannot resolve expanded CHECKS configuration scope")?;
    let mut expanded = changeset.clone();
    expanded.changed_files = tracked
        .changed_files
        .into_iter()
        .filter(|file| directories.iter().any(|directory| file.path.starts_with(directory)))
        .collect();
    // Supplemental coverage is not a real diff: size checks must not count the
    // tracked tree, and line-scoped checks must inspect every line in it.
    expanded.whole_repo = true;
    expanded.file_diffs.clear();
    expanded.file_line_deltas.clear();
    tracing::info!(directories = ?directories, files = expanded.changed_files.len(), "expanded CHECKS configuration scope");
    Ok(Some(expanded))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{ChangeKind, ChangedFile};

    #[test]
    fn ordinary_changes_do_not_enumerate_tracked_files() {
        let changeset = ChangeSet::new(vec![ChangedFile {
            path: "src/lib.rs".into(),
            kind: ChangeKind::Modified,
            old_path: None,
        }]);
        assert!(
            expanded_file_scope(&changeset, || panic!("ordinary diffs must stay scoped"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn renamed_config_covers_both_directories_but_not_siblings() {
        let changeset = ChangeSet::new(vec![ChangedFile {
            path: "new/CHECKS.yaml".into(),
            kind: ChangeKind::Renamed,
            old_path: Some("old/CHECKS.yaml".into()),
        }]);
        let expanded = expanded_file_scope(&changeset, || {
            Ok(ChangeSet::new(
                ["old/untouched.rs", "new/untouched.rs", "sibling/untouched.rs"]
                    .into_iter()
                    .map(|path| ChangedFile {
                        path: path.into(),
                        kind: ChangeKind::Modified,
                        old_path: None,
                    })
                    .collect(),
            ))
        })
        .unwrap()
        .unwrap();
        assert!(
            expanded
                .changed_files
                .iter()
                .any(|f| f.path == Path::new("old/untouched.rs"))
        );
        assert!(
            expanded
                .changed_files
                .iter()
                .any(|f| f.path == Path::new("new/untouched.rs"))
        );
        assert!(
            !expanded
                .changed_files
                .iter()
                .any(|f| f.path == Path::new("sibling/untouched.rs"))
        );
    }

    #[test]
    fn enumeration_failure_is_not_an_empty_success() {
        let changeset = ChangeSet::new(vec![ChangedFile {
            path: "sub/CHECKS.toml".into(),
            kind: ChangeKind::Deleted,
            old_path: None,
        }]);
        let error = expanded_file_scope(&changeset, || anyhow::bail!("tracked files unavailable")).unwrap_err();
        assert!(format!("{error:#}").contains("cannot resolve expanded CHECKS configuration scope"));
        assert!(format!("{error:#}").contains("tracked files unavailable"));
    }
}
