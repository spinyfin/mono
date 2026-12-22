//! Guard tests ensuring `lib.rs` module declarations and local `pub use`
//! re-exports remain contiguous and alphabetically sorted.
//!
//! Keeping these blocks sorted spreads concurrent additions across the file and
//! prevents `rustfmt` from splitting its reorder groups. If a test here fails,
//! insert your new `mod` or `pub use` in alphabetical position — do NOT append
//! it to the end.

fn section_between<'a>(src: &'a str, start_marker: &str, end_marker: Option<&str>) -> &'a str {
    let start = src
        .find(start_marker)
        .unwrap_or_else(|| panic!("missing marker {start_marker:?} in lib.rs"));
    let rest = &src[start + start_marker.len()..];
    match end_marker {
        Some(end) => {
            let end_idx = rest
                .find(end)
                .unwrap_or_else(|| panic!("missing marker {end:?} in lib.rs"));
            &rest[..end_idx]
        }
        None => rest,
    }
}

#[test]
fn lib_mod_declarations_are_contiguous_and_sorted() {
    lib_mod_declarations_are_contiguous_and_sorted_in(include_str!("lib.rs"));
}

fn lib_mod_declarations_are_contiguous_and_sorted_in(src: &str) {
    let block = section_between(src, "// ---- module tree ----", Some("// ---- local re-exports ----"));

    let mut mods = Vec::new();
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let name = trimmed
            .strip_prefix("pub ")
            .or_else(|| trimmed.strip_prefix("pub(crate) "))
            .unwrap_or(trimmed)
            .strip_prefix("mod ")
            .and_then(|s| s.strip_suffix(';'))
            .unwrap_or_else(|| {
                panic!(
                    "unexpected non-mod item in module tree block: {trimmed:?}. \
                     Keep only non-test `mod` / `pub mod` declarations here."
                )
            });
        mods.push(name);
    }

    assert!(!mods.is_empty(), "declaration block looks empty or truncated");

    let mut expected = mods.clone();
    expected.sort_unstable();
    assert_eq!(
        mods, expected,
        "`mod` declarations in lib.rs are not in alphabetical order. \
         Insert new modules in sorted position (do not append to the end)."
    );
}

#[test]
fn lib_local_pub_uses_are_contiguous_and_sorted() {
    lib_local_pub_uses_are_contiguous_and_sorted_in(include_str!("lib.rs"));
}

fn lib_local_pub_uses_are_contiguous_and_sorted_in(src: &str) {
    let block = section_between(
        src,
        "// ---- local re-exports ----",
        Some("// ---- crate-internal re-exports ----"),
    );

    let mut reexport_mods = Vec::new();
    let mut in_multiline_stmt = false;
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if in_multiline_stmt {
            if trimmed.ends_with(';') {
                in_multiline_stmt = false;
            }
            continue;
        }
        let rest = trimmed.strip_prefix("pub use ").unwrap_or_else(|| {
            panic!(
                "unexpected item in local re-exports block: {trimmed:?}. \
                 Keep only local `pub use` statements here."
            )
        });
        let module = rest
            .split("::")
            .next()
            .expect("pub use statement must have a module path");
        reexport_mods.push(module);
        if !trimmed.ends_with(';') {
            in_multiline_stmt = true;
        }
    }
    assert!(!in_multiline_stmt, "unterminated `pub use` statement in lib.rs");

    assert!(!reexport_mods.is_empty(), "declaration block looks empty or truncated");

    let mut expected = reexport_mods.clone();
    expected.sort_unstable();
    assert_eq!(
        reexport_mods, expected,
        "local `pub use` re-exports in lib.rs are not in alphabetical order by module. \
         Insert new re-exports in sorted position (do not append to the end)."
    );
}

#[test]
fn lib_test_mods_are_sorted() {
    lib_test_mods_are_sorted_in(include_str!("lib.rs"));
}

fn lib_test_mods_are_sorted_in(src: &str) {
    let block = section_between(src, "// ---- test support and unit tests ----", None);

    let test_mods: Vec<&str> = block
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed.strip_prefix("mod ").and_then(|s| s.strip_suffix(';'))
        })
        .collect();

    assert!(!test_mods.is_empty(), "declaration block looks empty or truncated");

    let mut expected = test_mods.clone();
    expected.sort_unstable();
    assert_eq!(
        test_mods, expected,
        "`#[cfg(test)] mod` declarations in lib.rs are not in alphabetical order. \
         Insert new test modules in sorted position (do not append to the end)."
    );
}

fn module_name(line: &str) -> Option<&str> {
    let name = line
        .strip_prefix("pub ")
        .or_else(|| line.strip_prefix("pub(crate) "))
        .unwrap_or(line)
        .strip_prefix("mod ")?
        .strip_suffix(';')?;
    (!name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')).then_some(name)
}

/// Crate-root items that belong in the test-support tail: `#[cfg(test)]`
/// items, the hidden `test_support` module, or a hidden re-export from that
/// module / the crate-root hidden support symbols. `#[doc(hidden)]` alone is
/// not membership — production API also uses it.
fn is_test_support_item(line: &str, attributes: &[&str]) -> bool {
    if attributes.contains(&"#[cfg(test)]") {
        return true;
    }
    if !attributes.contains(&"#[doc(hidden)]") {
        return false;
    }
    if module_name(line) == Some("test_support") {
        return true;
    }
    line.strip_prefix("pub use ").is_some_and(|rest| {
        let path = rest.trim_end_matches(';');
        path.starts_with("test_support::")
            || path == "pr_flow::insert_question"
            || path == "pr_state::FakePrStateChecker"
    })
}

fn validate_item_sections(src: &str) -> Result<(), String> {
    let lines: Vec<_> = src.lines().collect();
    let marker = |text| {
        lines
            .iter()
            .position(|line| *line == text)
            .expect("missing section marker")
    };
    let modules = marker("// ---- module tree ----");
    let exports = marker("// ---- local re-exports ----");
    let internal = marker("// ---- crate-internal re-exports ----");
    let tests = marker("// ---- test support and unit tests ----");
    assert!(modules < exports && exports < internal && internal < tests);
    let names: std::collections::HashSet<_> = lines.iter().filter_map(|line| module_name(line)).collect();
    for (index, line) in lines.iter().enumerate() {
        let attributes: Vec<_> = lines[..index]
            .iter()
            .rev()
            .take_while(|line| line.starts_with("#["))
            .copied()
            .collect();
        let test_item = is_test_support_item(line, &attributes);
        if module_name(line).is_some() {
            let in_module_tree = modules < index && index < exports && !test_item;
            let in_test_tail = index > tests
                && if line.starts_with("mod ") {
                    lines.get(index - 1) == Some(&"#[cfg(test)]")
                } else {
                    test_item
                };
            if !in_module_tree && !in_test_tail {
                return Err(format!(
                    "module outside its expected section or not a cfg(test) / named test-support item: {line}"
                ));
            }
        }
        if let Some((module, _)) = line.strip_prefix("pub use ").and_then(|rest| rest.split_once("::"))
            && names.contains(module)
        {
            let in_exports = exports < index && index < internal && !test_item;
            let in_test_tail = index > tests && test_item;
            if !in_exports && !in_test_tail {
                return Err(format!(
                    "local re-export outside its expected section or not a cfg(test) / named test-support item: {line}"
                ));
            }
        }
    }
    Ok(())
}

#[test]
fn lib_items_stay_in_their_sections() {
    validate_item_sections(include_str!("lib.rs")).unwrap();
}

#[test]
fn section_guard_rejects_misplaced_items() {
    let src = include_str!("lib.rs");
    for declaration in [
        "mod misplaced;",
        "pub mod misplaced;",
        "pub(crate) mod misplaced;",
        "pub use attentions::Example;",
    ] {
        let misplaced = format!("{declaration}\n{src}");
        assert!(
            validate_item_sections(&misplaced).is_err(),
            "accepted prefix: {declaration}"
        );
    }
    for declaration in [
        "pub use attentions::Example;",
        "mod workitems_tests;",
        "pub mod misplaced;",
    ] {
        let misplaced = format!("{src}\n{declaration}\n");
        assert!(
            validate_item_sections(&misplaced).is_err(),
            "accepted tail: {declaration}"
        );
    }
}

#[test]
fn section_guard_accepts_new_boundary_items() {
    let src = include_str!("lib.rs")
        .replace("// ---- module tree ----", "// ---- module tree ----\nmod aaa_first;")
        .replace(
            "// ---- local re-exports ----",
            "mod zzz_last;\n// ---- local re-exports ----\npub use aaa_first::First;",
        )
        .replace(
            "// ---- crate-internal re-exports ----",
            "pub use zzz_last::Last;\n// ---- crate-internal re-exports ----",
        )
        .replace(
            "#[cfg(test)]\nmod answer_proposed_edit_tests;",
            "#[cfg(test)]\nmod aaa_tests;\n#[cfg(test)]\nmod answer_proposed_edit_tests;",
        );
    let src = format!("{src}\n#[cfg(test)]\nmod zzz_tests;\n");
    validate_item_sections(&src).unwrap();
    lib_mod_declarations_are_contiguous_and_sorted_in(&src);
    lib_local_pub_uses_are_contiguous_and_sorted_in(&src);
    lib_test_mods_are_sorted_in(&src);
}

#[test]
fn section_guard_rejects_hidden_production_items_in_the_test_tail() {
    let src = include_str!("lib.rs");
    for declaration in [
        "#[doc(hidden)]\npub mod misplaced;",
        "#[doc(hidden)]\npub use attentions::Example;",
        "#[doc(hidden)]\nmod misplaced;",
    ] {
        let misplaced = format!("{src}\n{declaration}\n");
        assert!(
            validate_item_sections(&misplaced).is_err(),
            "accepted hidden tail: {declaration}"
        );
    }
}

#[test]
fn section_guard_accepts_hidden_production_items_in_production_sections() {
    let src = include_str!("lib.rs")
        .replace(
            "// ---- module tree ----",
            "// ---- module tree ----\n#[doc(hidden)]\nmod aaa_hidden;",
        )
        .replace(
            "// ---- local re-exports ----",
            "// ---- local re-exports ----\n#[doc(hidden)]\npub use aaa_hidden::Hidden;",
        );
    validate_item_sections(&src).unwrap();
}

#[test]
fn section_guard_accepts_named_hidden_test_support_in_the_test_tail() {
    let src = include_str!("lib.rs");
    validate_item_sections(src).unwrap();
    let extra = format!("{src}\n#[doc(hidden)]\npub use test_support::open_with_cached_schema;\n");
    validate_item_sections(&extra).unwrap();
}
