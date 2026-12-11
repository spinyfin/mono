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
    let src = include_str!("lib.rs");
    let block = section_between(src, "// ---- module tree ----", Some("// ---- local re-exports ----"));

    let mut mods = Vec::new();
    for line in block.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        let name = trimmed
            .strip_prefix("pub ")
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

    assert_eq!(mods.first(), Some(&"answer_actions"));
    assert_eq!(mods.last(), Some(&"workitems"));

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
    let src = include_str!("lib.rs");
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

    assert_eq!(reexport_mods.first(), Some(&"attachments"));
    assert_eq!(reexport_mods.last(), Some(&"unverified_local_workers"));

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
    let src = include_str!("lib.rs");
    let block = section_between(src, "// ---- test support and unit tests ----", None);

    let test_mods: Vec<&str> = block
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed.strip_prefix("mod ").and_then(|s| s.strip_suffix(';'))
        })
        .collect();

    assert_eq!(test_mods.first(), Some(&"answer_proposed_edit_tests"));
    assert_eq!(test_mods.last(), Some(&"tests"));

    let mut expected = test_mods.clone();
    expected.sort_unstable();
    assert_eq!(
        test_mods, expected,
        "`#[cfg(test)] mod` declarations in lib.rs are not in alphabetical order. \
         Insert new test modules in sorted position (do not append to the end)."
    );
}
