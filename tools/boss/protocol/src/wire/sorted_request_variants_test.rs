/// Asserts that `FrontendRequest` variants are in alphabetical order.
///
/// This test fails when a variant is inserted out of order. If you are
/// adding a new variant, insert it in the correct alphabetical position
/// in the enum — do NOT append it to the end.  Keeping variants sorted
/// spreads concurrent additions across the file and cuts merge conflicts.
#[test]
fn frontend_request_variants_are_alphabetically_sorted() {
    let src = concat!(include_str!("requests.rs"), "\n", include_str!("requests_tail.rs"));
    let variants: Vec<&str> = src
        .lines()
        .filter_map(|l| {
            let t = l.trim();
            if t.chars().next().is_some_and(|c| c.is_uppercase()) {
                // Extract just the variant name (up to the first
                // non-alphanumeric character: space, `{`, or `,`).
                t.split_once(|c: char| !c.is_alphanumeric())
                    .map(|(name, _)| name)
                    .or(Some(t))
            } else {
                None
            }
        })
        .collect();

    assert_eq!(variants.first(), Some(&"AbandonCiRemediation"));
    assert_eq!(variants.last(), Some(&"WriteGatekeeperNotes"));
    assert!(variants.contains(&"ClearPredecessor"));
    assert!(variants.contains(&"ReadCiJobLog"));

    let mut expected = variants.clone();
    expected.sort_by_key(|s| s.to_ascii_lowercase());

    assert_eq!(
        variants, expected,
        "FrontendRequest variants are not in alphabetical order. \
         Insert new variants in sorted position (do not append to the end)."
    );
}

/// Asserts that `FrontendEvent` variants are in alphabetical order.
///
/// This test fails when a variant is inserted out of order. If you are
/// adding a new variant, insert it in the correct alphabetical position
/// in the enum — do NOT append it to the end. Keeping variants sorted
/// spreads concurrent additions across the file and cuts merge conflicts.
#[test]
fn frontend_event_variants_are_alphabetically_sorted() {
    let full = include_str!("events.rs");
    let enum_start = full
        .find("pub enum FrontendEvent {")
        .expect("FrontendEvent enum header must exist");
    let enum_body = &full[enum_start..];
    let enum_end = enum_body
        .find("\n}")
        .expect("FrontendEvent enum closing brace must exist");
    let src = &enum_body[..enum_end];

    let variants: Vec<&str> = src
        .lines()
        .filter_map(|l| {
            let t = l.trim();
            if t.chars().next().is_some_and(|c| c.is_uppercase()) {
                // Extract just the variant name (up to the first
                // non-alphanumeric character: space, `{`, or `,`).
                t.split_once(|c: char| !c.is_alphanumeric())
                    .map(|(name, _)| name)
                    .or(Some(t))
            } else {
                None
            }
        })
        .collect();

    assert_eq!(variants.first(), Some(&"AnswerAgentRunsList"));
    assert_eq!(variants.last(), Some(&"WorkTreeUpdate"));
    assert!(variants.contains(&"GatekeeperEvent"));
    assert!(variants.contains(&"IdeaGraduated"));

    let mut expected = variants.clone();
    expected.sort_by_key(|s| s.to_ascii_lowercase());

    assert_eq!(
        variants, expected,
        "FrontendEvent variants are not in alphabetical order. \
         Insert new variants in sorted position (do not append to the end)."
    );
}
