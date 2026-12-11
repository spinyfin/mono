/// Asserts that the `mod` declarations in `app.rs` stay in one alphabetically
/// sorted block. Insert a new module in its sorted position instead of
/// appending it: concurrent additions then land in different places and stop
/// conflicting with each other.
#[test]
fn app_module_declarations_are_alphabetically_sorted() {
    let names: Vec<&str> = include_str!("../app.rs")
        .lines()
        .filter_map(|line| {
            let rest = line
                .strip_prefix("pub(crate) ")
                .or_else(|| line.strip_prefix("pub(super) "))
                .or_else(|| line.strip_prefix("pub "))
                .unwrap_or(line);
            rest.strip_prefix("mod ")?.strip_suffix(';')
        })
        .collect();

    assert!(names.len() > 10, "expected to find app.rs module declarations");

    let mut expected = names.clone();
    expected.sort_unstable();
    assert_eq!(
        names, expected,
        "app.rs module declarations are not sorted. Insert new modules in sorted position (do not append)."
    );
}
