//! Checkleft check: fail a change whose `.proto` files are not backward
//! compatible with the same files at the change's base revision.
//!
//! Registered under the canonical id `proto/breaking`. Runs inside the
//! checkleft wasm host. For every `.proto` file the framework schedules it on,
//! the check parses the file as it is now and as it was at the base revision
//! (the base content the host already supplies through
//! [`ChangeSet::base_files`](checkleft_check_sdk::ChangeSet::base_files)), and
//! applies the protocol evolution rules a fleet of independently upgraded
//! peers depends on:
//!
//! - field numbers are permanent: no number reuse, no type, cardinality,
//!   name, oneof or `json_name` change on an existing number;
//! - a removed field or enum value must `reserved` both its number and its
//!   name, and a reservation is never dropped;
//! - no enum value renumbering or renaming;
//! - no message, enum, service or RPC removal or rename;
//! - no package or syntax change;
//! - no change to an existing RPC's request type, response type or streaming.
//!
//! Each violation is one finding at the line in the new file (for a removed
//! definition, at the line of the definition that used to contain it).
//!
//! Parsing is done in-process by `protox-parse`, a pure-Rust protobuf parser
//! that produces a `FileDescriptorProto` with source spans, so the check needs
//! no `protoc` or `buf`.
//!
//! ## Imported types
//!
//! Every type reference resolves, with protobuf's scoping rules, to a canonical
//! name declared in the file or in a file its imports make visible (direct
//! imports and their transitive `import public` chain). The base revision is
//! resolved through the base imports and base file contents, the current one
//! through the current ones. The guarantee:
//!
//! - A field or RPC whose type has a different canonical name is a violation,
//!   whether the reference was edited or an import change altered its meaning.
//!   So is the same name coming from a different declaring file (a rename of
//!   that file within the change is followed).
//! - An import is looked up under each ancestor directory of the importing
//!   file, so the include root must be one of them. Two matches are an error.
//! - Only files covered by this check instance's effective config (enabled,
//!   with `include`/`exclude` applied, including nested `CHECKS.yaml`
//!   overrides) can be imported, so each imported declaration is itself
//!   compared when it changes. A reference that needs any other file
//!   (including `google/protobuf/*`) is an error. So is a name that such a
//!   file could shadow: one found outside the file's package while some
//!   import is unavailable.
//! - The host supplies each imported file's base content; a changed file is
//!   never compared with imports read only at the current revision.
//! - Changing a file so a type it re-exported through `import public` is no
//!   longer re-exported or comes from a different declaring file fails on the
//!   changed file (renames within the change are followed).
//! - Only changed files are compared. A new declaration (or new `import public`
//!   re-export) in an imported file that shadows a name in an unchanged
//!   importer is not detected unless the importer changes in the same change.
//!
//! ## Which files
//!
//! The check carries no file filter of its own. A `CHECKS.yaml` instance
//! scopes it with the framework's `include` globs to the protocol directories
//! that declare a compatibility contract:
//!
//! ```yaml
//! - id: proto/breaking
//!   scope: files-including-removed
//!   include:
//!     - "tools/boss/protocol-spoke/proto/**/*.proto"
//!   policy:
//!     severity: error
//! ```
//!
//! ## Base revision
//!
//! - A file that is **new** in the change has nothing to be compatible with
//!   and passes.
//! - A **modified** file is compared with its own base-revision content; a
//!   **renamed** file with the content of its old path.
//! - A modified or renamed file whose base content is **unavailable** on a
//!   change run is an error finding, never a silent pass: checkleft deepens
//!   shallow checkouts to reach the merge base itself, so a missing base means
//!   the comparison could not be made and the gate must say so.
//! - Under `checkleft run --all` there is no base revision (every tracked file
//!   is listed as modified against nothing), so the check is a documented
//!   no-op, like `change/file-count`.
//! - Use `scope: files-including-removed` to compare deleted files and renames
//!   leaving the include scope against an empty schema, reporting removed
//!   definitions at line 1 of the old path.
//!
//! The check has no configuration.

use std::collections::{BTreeMap, BTreeSet};

mod compare;
#[cfg(test)]
mod fixtures;
#[cfg(test)]
mod import_tests;
mod imports;
#[cfg(test)]
mod regression_tests;
mod resolve;
mod schema;
#[cfg(test)]
mod tests;

use checkleft_check_sdk::{ChangeKind, ChangeSet, ChangedFile, CheckInput, Finding, check};

pub use compare::{Violation, compare};
pub use imports::Lookup;
pub use schema::{Import, ParseFailure, Schema, parse, parse_with_imports};

#[check(
    name = "proto/breaking",
    description = "fails a change whose .proto files are not backward compatible with the same files at the change's base revision",
    severity = error,
    access_scope = declared_files,
    required_files = proto_breaking_required_files,
    needs_base_files = true
)]
pub fn proto_breaking_check(input: CheckInput) -> Vec<Finding> {
    // `--all` lists every tracked file as modified with no base revision; there
    // is nothing to compare against, so this is a documented no-op.
    if input.changeset.whole_repo {
        return Vec::new();
    }

    let changeset = &input.changeset;
    let base_lookup = |path: &str| changeset.base_file_content(path).map(str::to_owned);
    let current_lookup = |path: &str| std::fs::read_to_string(path).ok();
    let revisions = Revisions {
        base: &base_lookup,
        current: &current_lookup,
        renames: renames(changeset),
    };

    let mut findings = Vec::new();
    for file in &input.changeset.changed_files {
        match file.kind {
            // Nothing to be compatible with.
            ChangeKind::Added => continue,
            ChangeKind::Modified | ChangeKind::Renamed | ChangeKind::Deleted => {}
        }
        let Some(base) = input.changeset.base_content_for(file) else {
            findings.push(base_unavailable(file));
            continue;
        };
        if file.kind == ChangeKind::Deleted {
            findings.extend(check_file(file, base, "", &revisions));
            continue;
        }
        let Ok(new_source) = std::fs::read_to_string(&file.path) else {
            findings.push(
                Finding::error(format!("`{}` could not be read from the sandbox", file.path))
                    .at(&file.path, 1)
                    .with_remediation("Report this: the host scheduled the check on a file it did not stage."),
            );
            continue;
        };
        findings.extend(check_file(file, base, &new_source, &revisions));
    }
    findings
}

/// The files the check reads besides the changeset: every path the changed
/// files' imports could name, at either revision. The host calls this until the
/// set stops growing, which follows `import public` chains.
pub fn proto_breaking_required_files(changeset: &ChangeSet, _config_json: &str) -> Vec<String> {
    let mut required = BTreeSet::new();
    if changeset.whole_repo {
        return Vec::new();
    }
    for file in &changeset.changed_files {
        if file.kind == ChangeKind::Added {
            continue;
        }
        if let Some(base) = changeset.base_content_for(file) {
            let base_path = file.old_path.as_deref().unwrap_or(&file.path);
            imports::required_paths(
                base_path,
                base,
                &|path| changeset.base_file_content(path).map(str::to_owned),
                &mut required,
            );
        }
        if file.kind != ChangeKind::Deleted
            && let Ok(source) = std::fs::read_to_string(&file.path)
        {
            imports::required_paths(
                &file.path,
                &source,
                &|path| std::fs::read_to_string(path).ok(),
                &mut required,
            );
        }
    }
    required.into_iter().collect()
}

/// How to read imported files at each revision.
pub struct Revisions<'a> {
    pub base: &'a Lookup<'a>,
    pub current: &'a Lookup<'a>,
    /// Old path to new path for files renamed by the change.
    pub renames: BTreeMap<String, String>,
}

fn renames(changeset: &ChangeSet) -> BTreeMap<String, String> {
    changeset
        .changed_files
        .iter()
        .filter_map(|file| Some((file.old_path.clone()?, file.path.clone())))
        .collect()
}

/// Compare one file's base-revision text with its current text and turn each
/// violation into a finding on the new file.
pub fn check_file(file: &ChangedFile, base_source: &str, new_source: &str, revisions: &Revisions<'_>) -> Vec<Finding> {
    let base_label = file.old_path.as_deref().unwrap_or(&file.path);
    let mut old = match schema::parse_with_imports(base_label, base_source, revisions.base) {
        Ok(schema) => schema,
        Err(failure) if failure.unresolved_type => {
            return vec![resolution_failure(file, base_label, &failure, true)];
        }
        Err(failure) => {
            return vec![
                Finding::error(format!(
                    "base revision of `{base_label}` does not parse, so compatibility cannot be checked: {}",
                    failure.message
                ))
                .at(&file.path, 1)
                .with_remediation(
                    "The base revision is what peers were built from. If it is genuinely unparseable, fix it in its own change first.",
                ),
            ];
        }
    };
    let new = match schema::parse_with_imports(&file.path, new_source, revisions.current) {
        Ok(schema) => schema,
        Err(failure) if failure.unresolved_type => {
            return vec![resolution_failure(file, &file.path, &failure, false)];
        }
        Err(failure) => {
            return vec![
                Finding::error(format!("`{}` does not parse: {}", file.path, failure.message))
                    .at(&file.path, failure.line.unwrap_or(1))
                    .with_remediation(
                        "Fix the syntax error; the compatibility rules are checked once the file parses.",
                    ),
            ];
        }
    };

    for declaring_file in old.external.values_mut() {
        if let Some(renamed) = revisions.renames.get(declaring_file) {
            declaring_file.clone_from(renamed);
        }
    }
    for declaring_file in old.public_symbols.values_mut() {
        if let Some(renamed) = revisions.renames.get(declaring_file) {
            declaring_file.clone_from(renamed);
        }
    }

    compare::compare(&old, &new)
        .into_iter()
        .map(|violation| {
            Finding::error(format!("backward-incompatible schema change: {}", violation.message))
                .at(&file.path, violation.line)
                .with_remediation(violation.remediation)
        })
        .collect()
}

fn resolution_failure(file: &ChangedFile, label: &str, failure: &ParseFailure, base: bool) -> Finding {
    let revision = if base { "base revision of " } else { "" };
    Finding::error(format!(
        "{revision}`{label}` has a type reference that cannot be established: {}",
        failure.message
    ))
    .at(&file.path, if base { 1 } else { failure.line.unwrap_or(1) })
    .with_remediation(
        "Declare the type in this file or in an imported file inside this check's `include` scope, under an ancestor directory of this file; both the base and current revisions must resolve.",
    )
}

fn base_unavailable(file: &ChangedFile) -> Finding {
    let base_label = file.old_path.as_deref().unwrap_or(&file.path);
    Finding::error(format!(
        "base-revision content of `{base_label}` is unavailable, so its backward compatibility cannot be checked"
    ))
    .at(&file.path, 1)
    .with_remediation(
        "The check compares the file with the change's base revision and refuses to pass without it. Make sure the base revision is reachable in this checkout (checkleft deepens shallow clones itself); if the file is new in this change, record it as added rather than modified.",
    )
}

// NOTE: this crate is an rlib, NOT a standalone wasm component. The component
// ABI (`export_checks!` → `list-checks`/`run-check`) is wired ONCE in the
// aggregating `checkleft-preinstalled-bundle` crate, which links this check
// into a single multiplexed component.
