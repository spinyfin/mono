/// Keep each declaration partition sorted to spread concurrent additions.
/// The compiler rejects duplicates when the partitions form each wire enum.
fn sorted_variants(source: &str) -> Vec<&str> {
    let variants: Vec<_> = source
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            line.chars()
                .next()
                .is_some_and(char::is_uppercase)
                .then(|| line.split(|c: char| !c.is_alphanumeric()).next().unwrap())
        })
        .collect();
    assert_sorted(&variants);
    variants
}

fn assert_sorted(variants: &[&str]) {
    let mut expected = variants.to_vec();
    expected.sort_by_key(|name| name.to_ascii_lowercase());
    assert_eq!(
        variants, expected,
        "Insert variants in alphabetical order within their declaration partition"
    );
}

#[test]
fn frontend_request_variants_are_alphabetically_sorted() {
    let source = concat!(include_str!("requests.rs"), "\n", include_str!("requests_tail.rs"));
    let mut variants = sorted_variants(source);
    assert_sorted(crate::rpc::REQUEST_NAMES);
    variants.extend_from_slice(crate::rpc::REQUEST_NAMES);
    variants.sort_by_key(|name| name.to_ascii_lowercase());
    assert_eq!(variants.first(), Some(&"AbandonCiRemediation"));
    assert_eq!(variants.last(), Some(&"WriteGatekeeperNotes"));
    assert!(variants.contains(&"ClearPredecessor"));
    assert!(variants.contains(&"ReadCiJobLog"));
}

#[test]
fn frontend_event_variants_are_alphabetically_sorted() {
    let source = include_str!("events.rs")
        .split("crate::rpc::rpc_events! {")
        .nth(1)
        .unwrap();
    let source = source.split("\n}").next().unwrap();
    let mut variants = sorted_variants(source);
    assert_sorted(crate::rpc::REPLY_NAMES);
    variants.extend_from_slice(crate::rpc::REPLY_NAMES);
    variants.sort_by_key(|name| name.to_ascii_lowercase());
    assert_eq!(variants.first(), Some(&"ActivityFeed"));
    assert_eq!(variants.last(), Some(&"WorkTreeUpdate"));
    assert!(variants.contains(&"GatekeeperEvent"));
    assert!(variants.contains(&"IdeaGraduated"));
}
