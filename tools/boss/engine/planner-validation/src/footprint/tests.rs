use super::*;

const ENTRY: &str = "Scope: in-scope
Major deliverables:
1. Add the handler: validate inputs and return a result.
2. Cover the handler with tests.
Likely changed files:
- `src/handler.rs`
- `tests/handler_*.rs` (~2 files)
Estimated size: ~3 files / ~400 changed lines
Effort: medium
Dependencies: none";

const MECHANICAL_BYPASS: &str = "BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into a focused crate";

#[test]
fn mechanical_refactor_bypass_accepts_markdown_and_survives_brief() {
    for line in [
        MECHANICAL_BYPASS.to_owned(),
        format!("- **{MECHANICAL_BYPASS}**"),
        format!("* `{MECHANICAL_BYPASS}`"),
        format!("- **`{MECHANICAL_BYPASS}`**"),
        "- **BYPASS_CHANGE_FILE_COUNT=Mechanical refactor:** move handlers into a focused crate".to_owned(),
        "**BYPASS_CHANGE_FILE_COUNT**=Mechanical refactor: move handlers into a focused crate".to_owned(),
    ] {
        let doc = ENTRY.replace("~3 files", "~60 files");
        let footprint = parse_task_footprint(&format!("{doc}\n{line}")).unwrap();
        assert!(footprint.brief().contains(MECHANICAL_BYPASS));
        // The carried plan is itself accepted by the shared parser.
        assert!(
            parse_task_footprint(&format!(
                "Major deliverables:\n1. Move handlers.\n{}",
                footprint.brief()
            ))
            .is_ok()
        );
    }
}

#[test]
fn only_explicit_nonempty_mechanical_bypasses_allow_large_entries() {
    let doc = ENTRY.replace("~3 files", "~60 files");
    for line in [
        "".to_owned(),
        "BYPASS_CHANGE_FILE_COUNT=Mechanical refactor:   ".to_owned(),
        "BYPASS_CHANGE_FILE_COUNT=Small-overage allowance: 60 files".to_owned(),
        "BYPASS_CHANGE_FILE_COUNT=approved move".to_owned(),
        "BYPASS_CHANGE_FILE_COUNT: Mechanical refactor: move handlers".to_owned(),
        format!("```text\n{MECHANICAL_BYPASS}\n```"),
        format!("~~~\n{MECHANICAL_BYPASS}\n~~~"),
    ] {
        let error = parse_task_footprint(&format!("{doc}\n{line}")).unwrap_err();
        assert!(error.contains("exceeds limit"), "{error}");
        if line.starts_with("BYPASS_CHANGE_FILE_COUNT") {
            assert!(
                error.contains("BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>"),
                "{error}"
            );
        }
    }
}

#[test]
fn mechanical_bypass_preserves_markdown_in_moved_paths() {
    let bypass = "BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move `src/handlers.rs` and src/handlers/*";
    let doc = format!("{}\n{bypass}", ENTRY.replace("~3 files", "~60 files"));
    assert!(parse_task_footprint(&doc).unwrap().brief().contains(bypass));
}

#[test]
fn bypass_between_list_items_does_not_drop_later_files() {
    let doc = "Major deliverables:
1. Move handlers.
Likely changed files:
- `src/handler.rs`
BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into a focused crate
- `tests/handler_*.rs` (~2 files)
Estimated size: ~60 files / ~400 changed lines";
    let footprint = parse_task_footprint(doc).unwrap();
    assert_eq!(
        footprint.likely_changed_files,
        ["`src/handler.rs`", "`tests/handler_*.rs` (~2 files)"]
    );
    assert!(footprint.brief().contains(MECHANICAL_BYPASS));
}

#[test]
fn malformed_bypass_is_an_error_on_under_limit_entries() {
    let error = parse_task_footprint(&format!("{ENTRY}\nBYPASS_CHANGE_FILE_COUNT=approved move")).unwrap_err();
    assert!(
        error.contains("BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>"),
        "{error}"
    );
    assert!(!error.contains("exceeds limit"), "{error}");
}

#[test]
fn extra_bypass_source_honours_bypass_beside_fences_and_prose() {
    let options = TaskFootprintValidationOptions::default();
    for extra in [
        "Closed fence:\n```\nBYPASS_CHANGE_FILE_COUNT=Small-overage allowance: 60 files\n```\nBYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into a focused crate",
        "Unclosed fence:\n```\nEstimated size: ~9 files / ~100 changed lines\nBYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into a focused crate",
        "Major deliverables: mentioned in prose.\nEstimated size: mentioned in prose.\nBYPASS_CHANGE_FILE_COUNT=Mechanical refactor: move handlers into a focused crate",
    ] {
        let footprint =
            parse_task_footprint_with_options(&ENTRY.replace("~3 files", "~60 files"), Some(extra), options).unwrap();
        assert!(footprint.brief().contains(MECHANICAL_BYPASS), "{extra}");
    }
}

#[test]
fn mechanical_bypass_kill_switch_rejects_over_limit_and_ignores_directive() {
    let off = TaskFootprintValidationOptions {
        allow_mechanical_refactor_file_count_bypass: false,
    };
    let over = format!("{}\n{MECHANICAL_BYPASS}", ENTRY.replace("~3 files", "~60 files"));
    let error = parse_task_footprint_with_options(&over, None, off).unwrap_err();
    assert!(error.contains("exceeds limit"), "{error}");
    assert!(
        !error.contains("BYPASS_CHANGE_FILE_COUNT=Mechanical refactor: <what moved>"),
        "{error}"
    );
    assert!(
        parse_task_footprint_with_options(&format!("{ENTRY}\nBYPASS_CHANGE_FILE_COUNT=approved move"), None, off)
            .is_ok()
    );
}

#[test]
fn mechanical_bypass_preserves_all_other_footprint_checks() {
    let doc = format!("{}\n{MECHANICAL_BYPASS}", ENTRY.replace("~3 files", "~60 files"));
    for (body, expected) in [
        (doc.replace("~400 changed", "~1501 changed"), "1500 changed lines"),
        (
            doc.replace("2. Cover", "3. More work\n4. Another unit\n2. Cover"),
            "major deliverables exceeds",
        ),
        (doc.replace("(~2 files)", "(~61 files)"), "file list covers"),
        (
            doc.replace("Estimated size:", "Unknown size:"),
            "missing Estimated size",
        ),
        (
            doc.replace(
                "Likely changed files:\n- `src/handler.rs`\n- `tests/handler_*.rs` (~2 files)",
                "",
            ),
            "missing Likely changed files",
        ),
        (format!("{doc}\n{MECHANICAL_BYPASS}"), "duplicate file-count bypass"),
    ] {
        let error = parse_task_footprint(&body).unwrap_err();
        assert!(error.contains(expected), "{expected}: {error}");
    }
}

#[test]
fn parses_author_footprint_and_renders_brief() {
    let footprint = parse_task_footprint(ENTRY).unwrap();
    assert_eq!(footprint.deliverables.len(), 2);
    assert_eq!(
        footprint.likely_changed_files,
        ["`src/handler.rs`", "`tests/handler_*.rs` (~2 files)"]
    );
    assert_eq!((footprint.files, footprint.changed_lines), (3, 400));
    assert!(footprint.brief().contains("tests/handler_*.rs"));
    assert!(
        footprint
            .brief()
            .contains("Estimated size: ~3 files / ~400 changed lines")
    );
}

#[test]
fn missing_and_invalid_fields_fail_closed() {
    for (doc, reason) in [
        (ENTRY.replace("Estimated size: ~3 files / ~400 changed lines", ""), "missing Estimated size"),
        (ENTRY.replace("Likely changed files:\n- `src/handler.rs`\n- `tests/handler_*.rs` (~2 files)", ""), "missing Likely changed files"),
        (ENTRY.replace("Major deliverables:\n1. Add the handler: validate inputs and return a result.\n2. Cover the handler with tests.", ""), "missing numbered"),
        (ENTRY.replace("~3 files /", "~41 files /"), "exceeds limit"),
        (ENTRY.replace("~400 changed", "~1,501 changed"), "exceeds limit"),
        (ENTRY.replace("2. Cover", "3. Extra capability\n4. Another capability\n2. Cover"), "major deliverables exceeds"),
        (ENTRY.replace("~400", "unknown"), "positive integers"),
        (ENTRY.replace("(~2 files)", ""), "glob needs"),
        (ENTRY.replace("~3 files /", "~2 files /"), "file list covers"),
        (format!("{ENTRY}\nEstimated size: ~99 files / ~9000 changed lines"), "duplicate estimated size"),
    ] {
        let error = parse_task_footprint(&doc).unwrap_err();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[test]
fn accepts_limits_and_markdown_field_labels() {
    let doc = ENTRY
        .replace("~3 files / ~400", "~40 files / ~1,500")
        .replace("Major deliverables:", "**Major deliverables:**")
        .replace("Likely changed files:", "- **Likely changed files:**")
        .replace("Estimated size:", "**Estimated size:**");
    assert_eq!(parse_task_footprint(&doc).unwrap().changed_lines, 1500);
}

#[test]
fn fenced_examples_do_not_supply_fields() {
    assert!(parse_task_footprint(&format!("```markdown\n{ENTRY}\n```")).is_err());
}

#[test]
fn four_backtick_fence_hides_inner_three_backtick_example() {
    let hidden = format!("````md\n```\n{ENTRY}\n```\n````\n{ENTRY}");
    let footprint = parse_task_footprint(&hidden).unwrap();
    assert_eq!((footprint.files, footprint.changed_lines), (3, 400));
}

#[test]
fn list_indented_fence_does_not_supply_fields() {
    let indented = ENTRY
        .lines()
        .map(|line| format!("  {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let doc = format!("- example\n  ```\n{indented}\n  ```\n{ENTRY}");
    let footprint = parse_task_footprint(&doc).unwrap();
    assert_eq!((footprint.files, footprint.changed_lines), (3, 400));
    assert!(parse_task_footprint(&format!("- example\n  ```\n{indented}\n  ```")).is_err());
}

#[test]
fn preserves_recursive_inline_globs_and_counts_only_major_deliverables() {
    let doc = ENTRY
        .replace(
            "Likely changed files:\n- `src/handler.rs`\n- `tests/handler_*.rs` (~2 files)",
            "**Likely changed files:** `src/**/*.rs` (~3 files) — mechanical edits",
        )
        .replace(
            "2. Cover the handler with tests.",
            "   1. Nested detail\n   2. Another detail\n2. Cover the handler with tests.",
        );
    let footprint = parse_task_footprint(&doc).unwrap();
    assert_eq!(footprint.deliverables.len(), 2);
    assert!(footprint.brief().contains("`src/**/*.rs`"));
    assert!(parse_task_footprint(&ENTRY.replace("`src/handler.rs`", "`BUILD`")).is_ok());
}

#[test]
fn prose_between_deliverables_cannot_hide_an_oversized_list() {
    let doc = ENTRY.replace(
        "2. Cover",
        "   Note: preserve compatibility.\n3. Extra capability\n4. Another capability\n2. Cover",
    );
    assert!(parse_task_footprint(&doc).unwrap_err().contains("4 major deliverables"));
}

#[test]
fn star_glob_with_approximate_count_uses_that_count() {
    for (glob, phrase, count) in [
        (
            "tools/boss/docs/investigations/kiro-driver-artifacts/*",
            "(~6 new evidence files)",
            6usize,
        ),
        (
            "tools/boss/engine/driver/src/kiro/testdata/*.jsonl",
            "(~3 new files)",
            3,
        ),
        (
            "tools/boss/engine/driver/src/kiro/testdata/acceptance-*.jsonl",
            "(~3 new files)",
            3,
        ),
    ] {
        let doc = format!(
            "Major deliverables:\n1. Do the work.\nLikely changed files:\n- `{glob}` {phrase}\nEstimated size: ~{count} files / ~100 changed lines"
        );
        let footprint = parse_task_footprint(&doc).unwrap();
        assert_eq!(footprint.files, count, "{glob}");
        assert_eq!(footprint.likely_changed_files, [format!("`{glob}` {phrase}")], "{glob}");
    }
}

#[test]
fn glob_parse_error_names_the_unparsed_line() {
    let error = parse_task_footprint(&ENTRY.replace("(~2 files)", "(~0 files)")).unwrap_err();
    assert!(
        error.contains("`tests/handler_*.rs` (~0 files)"),
        "error must name the glob line: {error}"
    );
    assert!(error.contains("positive integers"), "{error}");
}

const LOCKFILE_ENTRY: &str = "Scope: in-scope
Major deliverables:
1. Retire npm.
Likely changed files:
- `package.json`
- `package-lock.json` (delete)
- `frontend/package-lock.json` (delete)
Estimated size: ~3 files / ~550 changed lines
Generated deletions: ~7851 lines (package-lock.json, frontend/package-lock.json)
Effort: small";

#[test]
fn generated_lockfile_deletions_are_reported_separately() {
    let footprint = parse_task_footprint(LOCKFILE_ENTRY).unwrap();
    assert_eq!(footprint.changed_lines, 550);
    let generated = footprint.generated_deletions.as_ref().unwrap();
    assert_eq!(generated.lines, 7851);
    assert_eq!(generated.paths, ["package-lock.json", "frontend/package-lock.json"]);
    assert!(
        footprint
            .brief()
            .contains("Generated deletions: ~7851 lines (package-lock.json, frontend/package-lock.json)")
    );

    let styled = LOCKFILE_ENTRY.replace(
        "Generated deletions: ~7851 lines (package-lock.json, frontend/package-lock.json)",
        "**Generated deletions:** ~7,851 lines (`package-lock.json`, `frontend/package-lock.json`)",
    );
    assert_eq!(
        parse_task_footprint(&styled)
            .unwrap()
            .generated_deletions
            .unwrap()
            .lines,
        7851
    );
}

#[test]
fn generated_deletions_still_count_toward_file_limit() {
    let doc = LOCKFILE_ENTRY.replace("~3 files", "~41 files");
    assert!(parse_task_footprint(&doc).unwrap_err().contains("exceeds limit"));
    let doc = LOCKFILE_ENTRY.replace("~3 files", "~2 files");
    assert!(parse_task_footprint(&doc).unwrap_err().contains("file list covers"));
}

#[test]
fn generated_deletions_do_not_excuse_other_lines() {
    let doc = LOCKFILE_ENTRY.replace("~550 changed", "~1,501 changed");
    assert!(parse_task_footprint(&doc).unwrap_err().contains("exceeds limit"));
}

#[test]
fn generated_deletions_fail_closed_naming_the_path_and_rule() {
    for (doc, path, rule) in [
        (
            LOCKFILE_ENTRY.replace("`frontend/package-lock.json` (delete)", "`frontend/package-lock.json`"),
            "frontend/package-lock.json",
            "marked (delete)",
        ),
        (
            LOCKFILE_ENTRY.replace(
                "`frontend/package-lock.json` (delete)",
                "`frontend/package-lock.json` (modify)",
            ),
            "frontend/package-lock.json",
            "marked (delete)",
        ),
        (
            LOCKFILE_ENTRY.replace(
                "(package-lock.json, frontend/package-lock.json)",
                "(package-lock.json, frontend/package-lock.json, other.json)",
            ),
            "other.json",
            "marked (delete)",
        ),
        (
            LOCKFILE_ENTRY.replace("frontend/package-lock.json", "frontend/data.json"),
            "frontend/data.json",
            "allowed generated lockfile",
        ),
        (
            LOCKFILE_ENTRY.replace(
                "(package-lock.json, frontend",
                "(package-lock.json, package-lock.json, frontend",
            ),
            "package-lock.json",
            "more than once",
        ),
        (
            LOCKFILE_ENTRY
                .replace("- `package.json`", "- `package.json` (delete)")
                .replace("(package-lock.json, frontend", "(package.json, frontend"),
            "package.json",
            "allowed generated lockfile",
        ),
    ] {
        let error = parse_task_footprint(&doc).unwrap_err();
        assert!(error.contains(path) && error.contains(rule), "{path}/{rule}: {error}");
    }
}

#[test]
fn generated_deletions_line_must_be_well_formed_and_unique() {
    for (doc, reason) in [
        (
            LOCKFILE_ENTRY.replace("~7851 lines (", "~7851 ("),
            "expected Generated deletions",
        ),
        (
            LOCKFILE_ENTRY.replace("~7851 lines", "lots of lines"),
            "positive integers",
        ),
        (
            LOCKFILE_ENTRY.replace("(package-lock.json, frontend/package-lock.json)", "()"),
            "empty path",
        ),
        (
            format!("{LOCKFILE_ENTRY}\nGenerated deletions: ~1 lines (yarn.lock)"),
            "duplicate generated deletions",
        ),
    ] {
        let error = parse_task_footprint(&doc).unwrap_err();
        assert!(error.contains(reason), "{reason}: {error}");
    }
}

#[test]
fn entries_without_generated_deletions_are_unchanged() {
    let footprint = parse_task_footprint(ENTRY).unwrap();
    assert_eq!(footprint.generated_deletions, None);
    assert!(!footprint.brief().contains("Generated deletions"));
    // A lockfile listed as (delete) without the explicit line still counts nothing special.
    let doc = LOCKFILE_ENTRY
        .replace(
            "Generated deletions: ~7851 lines (package-lock.json, frontend/package-lock.json)\n",
            "",
        )
        .replace("~550", "~8400");
    assert!(parse_task_footprint(&doc).unwrap_err().contains("exceeds limit"));
}
