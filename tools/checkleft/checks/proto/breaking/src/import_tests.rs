//! Behaviour of type references that reach into imported files.

use std::collections::BTreeMap;

use checkleft_check_sdk::{ChangeKind, ChangedFile, Finding};

use crate::{Revisions, check_file};

const COMMON: &str = "syntax = \"proto3\"; package p.v1; message Cursor {} message Reset {}";
const IMPORTER: &str = r#"syntax = "proto3";
package p.v1;
import "p/v1/common.proto";
message Envelope { Cursor cursor = 1; }
service Hub { rpc Call(Cursor) returns (Cursor); }
"#;

type Files<'a> = &'a [(&'a str, &'a str)];

/// Check `api/p/v1/board.proto` with the given imported files at each revision.
fn check(base: &str, new: &str, base_files: Files<'_>, new_files: Files<'_>) -> Vec<Finding> {
    let file = ChangedFile {
        path: "api/p/v1/board.proto".into(),
        old_path: None,
        kind: ChangeKind::Modified,
    };
    check_renaming(&file, base, new, base_files, new_files, &[])
}

fn check_renaming(
    file: &ChangedFile,
    base: &str,
    new: &str,
    base_files: Files<'_>,
    new_files: Files<'_>,
    renames: &[(&str, &str)],
) -> Vec<Finding> {
    let lookup = |files: Files<'_>, path: &str| {
        files
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, source)| (*source).to_owned())
    };
    let base_lookup = |path: &str| lookup(base_files, path);
    let current_lookup = |path: &str| lookup(new_files, path);
    let renames: BTreeMap<String, String> = renames
        .iter()
        .map(|(old, new)| ((*old).to_owned(), (*new).to_owned()))
        .collect();
    check_file(
        file,
        base,
        new,
        &Revisions {
            base: &base_lookup,
            current: &current_lookup,
            renames,
        },
    )
}

fn messages(findings: &[Finding]) -> String {
    findings
        .iter()
        .map(|f| f.message.as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

const STAGED: Files<'static> = &[("api/p/v1/common.proto", COMMON)];

#[test]
fn additive_change_to_a_file_with_imports_passes() {
    let new = IMPORTER.replace("cursor = 1;", "cursor = 1; optional string note = 2; Reset reset = 3;");
    let findings = check(IMPORTER, &new, STAGED, STAGED);
    assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn repointing_a_field_or_rpc_to_another_imported_type_fails() {
    for (from, to, expected) in [
        ("Cursor cursor", "Reset cursor", "changed type"),
        ("Call(Cursor)", "Call(Reset)", "changed its request type"),
        ("returns (Cursor)", "returns (Reset)", "changed its response type"),
    ] {
        let findings = check(IMPORTER, &IMPORTER.replace(from, to), STAGED, STAGED);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(findings[0].message.contains(expected), "{findings:?}");
        assert!(findings[0].message.contains("from `.p.v1.Cursor` to `.p.v1.Reset`"));
    }
}

#[test]
fn import_change_that_alters_the_meaning_of_a_name_fails() {
    // The same text, `Cursor`, now comes from a file in another package scope.
    let outer = "syntax = \"proto3\"; package p; message Cursor {}";
    let new = IMPORTER.replace("p/v1/common.proto", "p/outer.proto");
    let files: Files<'_> = &[("api/p/outer.proto", outer)];
    let findings = check(IMPORTER, &new, STAGED, files);
    assert!(
        messages(&findings).contains("from `.p.v1.Cursor` to `.p.Cursor`"),
        "{findings:?}"
    );
}

#[test]
fn same_name_from_a_different_file_fails() {
    let new = IMPORTER.replace("common.proto", "other.proto");
    let files: Files<'_> = &[("api/p/v1/other.proto", COMMON)];
    let findings = check(IMPORTER, &new, STAGED, files);
    assert_eq!(findings.len(), 3, "{findings:?}");
    assert!(messages(&findings).contains("declared in `api/p/v1/other.proto`"));
}

#[test]
fn renaming_an_imported_file_keeps_type_identity() {
    let new = IMPORTER.replace("common.proto", "shared.proto");
    let file = ChangedFile {
        path: "api/p/v1/board.proto".into(),
        old_path: None,
        kind: ChangeKind::Modified,
    };
    let findings = check_renaming(
        &file,
        IMPORTER,
        &new,
        STAGED,
        &[("api/p/v1/shared.proto", COMMON)],
        &[("api/p/v1/common.proto", "api/p/v1/shared.proto")],
    );
    assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn imported_base_content_decides_what_the_base_meant() {
    // Only the imported file differs between revisions: `Cursor` used to be
    // found in the outer package and is now declared in the importer's own.
    let base_common = "syntax = \"proto3\"; package p; message Cursor {}";
    let new_common = "syntax = \"proto3\"; package p.v1; message Cursor {}";
    let findings = check(
        IMPORTER,
        IMPORTER,
        &[("api/p/v1/common.proto", base_common)],
        &[("api/p/v1/common.proto", new_common)],
    );
    assert!(
        messages(&findings).contains("from `.p.Cursor` to `.p.v1.Cursor`"),
        "{findings:?}"
    );
}

#[test]
fn public_imports_are_followed_and_plain_transitive_imports_are_not() {
    let reexport = "syntax = \"proto3\"; package p.v1; import public \"p/v1/common.proto\";";
    let plain = "syntax = \"proto3\"; package p.v1; import \"p/v1/common.proto\";";
    let importer = IMPORTER.replace("common.proto", "facade.proto");
    for (facade, visible) in [(reexport, true), (plain, false)] {
        let files: Files<'_> = &[("api/p/v1/facade.proto", facade), ("api/p/v1/common.proto", COMMON)];
        let findings = check(&importer, &importer, files, files);
        assert_eq!(findings.is_empty(), visible, "{findings:?}");
    }
}

#[test]
fn references_no_covered_import_explains_fail_at_either_revision() {
    let timestamp = IMPORTER
        .replace(
            "package p.v1;",
            "package p.v1;\nimport \"google/protobuf/timestamp.proto\";",
        )
        .replace("cursor = 1;", "cursor = 1; google.protobuf.Timestamp at = 2;");
    let typo = IMPORTER.replace("Cursor cursor", "Cursr cursor");
    for (new, expected) in [(timestamp, "google/protobuf/timestamp.proto"), (typo, "Cursr")] {
        let findings = check(IMPORTER, &new, STAGED, STAGED);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(findings[0].message.contains("cannot resolve type"), "{findings:?}");
        assert!(findings[0].message.contains(expected), "{findings:?}");
    }
    // The imported file is not visible to the check at all.
    for (base_files, new_files, revision) in [
        (STAGED, &[][..], "`api/p/v1/board.proto`"),
        (&[][..], STAGED, "base revision of"),
    ] {
        let findings = check(IMPORTER, IMPORTER, base_files, new_files);
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert!(findings[0].message.contains(revision), "{findings:?}");
        assert!(findings[0].message.contains("not available: `p/v1/common.proto`"));
    }
}

#[test]
fn unavailable_imports_reject_names_they_could_shadow() {
    let outer = "syntax = \"proto3\"; package p; message Shared {}";
    let importer = "syntax = \"proto3\"; package p.v1; import \"p/outer.proto\"; import \"hidden.proto\"; message E { Shared s = 1; }";
    let files: Files<'_> = &[("api/p/outer.proto", outer)];
    let findings = check(importer, importer, files, files);
    assert!(
        messages(&findings).contains("not available: `hidden.proto`"),
        "{findings:?}"
    );

    let absolute = importer.replace("Shared s", ".p.Shared s");
    let findings = check(&absolute, &absolute, files, files);
    assert!(findings.is_empty(), "{findings:?}");
}

#[test]
fn an_import_matching_two_files_fails() {
    let files: Files<'_> = &[("api/p/v1/common.proto", COMMON), ("p/v1/common.proto", COMMON)];
    let findings = check(IMPORTER, IMPORTER, STAGED, files);
    assert!(messages(&findings).contains("is ambiguous"), "{findings:?}");
}

#[test]
fn an_import_that_does_not_parse_fails() {
    let findings = check(IMPORTER, IMPORTER, STAGED, &[("api/p/v1/common.proto", "message {")]);
    assert!(messages(&findings).contains("does not parse"), "{findings:?}");
}
