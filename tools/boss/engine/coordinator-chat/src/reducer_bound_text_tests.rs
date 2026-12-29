#[test]
fn truncated_fenced_tool_output_closes_the_fence_before_the_notice() {
    let text = format!("```text\n{}\n```", "x".repeat(200));
    let bounded = crate::reducer::bound_text(&text, 50);
    assert!(bounded.contains("\n```\n… truncated"), "{bounded}");
}

#[test]
fn truncated_four_backtick_tool_output_closes_with_four_backticks() {
    let text = format!("````text\n{}\n````", "x".repeat(200));
    let bounded = crate::reducer::bound_text(&text, 50);
    assert!(bounded.contains("\n````\n… truncated"), "{bounded}");
}

#[test]
fn truncated_list_indented_fence_closes_before_the_notice() {
    let text = format!("- example\n  ```text\n  {}\n  ```", "x".repeat(200));
    let bounded = crate::reducer::bound_text(&text, 40);
    assert!(bounded.contains("\n  ```\n… truncated"), "{bounded}");
    let notice = bounded.find("… truncated").unwrap();
    let ranges = boss_pr_template::fenced_code_block_ranges(&bounded);
    assert!(
        ranges.iter().all(|r| notice >= r.end || notice < r.start),
        "notice inside code block: {bounded}"
    );
}

#[test]
fn truncated_blockquoted_fence_closes_before_the_notice() {
    let text = format!("> ```text\n> {}\n> ```", "x".repeat(200));
    let bounded = crate::reducer::bound_text(&text, 40);
    assert!(bounded.contains("\n> ```\n… truncated"), "{bounded}");
    let notice = bounded.find("… truncated").unwrap();
    let ranges = boss_pr_template::fenced_code_block_ranges(&bounded);
    assert!(
        ranges.iter().all(|r| notice >= r.end || notice < r.start),
        "notice inside code block: {bounded}"
    );
}

#[test]
fn list_nested_fence_ended_by_unindented_line_appends_no_closer() {
    let text = format!("- x\n  ```text\n  a\nplain {}", "y".repeat(40));
    let bounded = crate::reducer::bound_text(&text, 25);
    assert!(bounded.starts_with("- x\n  ```text\n  a\nplain"), "{bounded}");
    assert!(!bounded.contains("\n  ```\n"), "unexpected closer: {bounded}");
    assert_eq!(bounded.matches("```").count(), 1, "{bounded}");
    let notice = bounded.find("… truncated").unwrap();
    let ranges = boss_pr_template::fenced_code_block_ranges(&bounded);
    assert!(
        ranges.iter().all(|r| notice >= r.end || notice < r.start),
        "notice inside code block: {bounded}"
    );
}

#[test]
fn blockquoted_fence_ended_by_unquoted_line_appends_no_closer() {
    let text = format!("> ```text\n> a\nplain {}", "y".repeat(40));
    let bounded = crate::reducer::bound_text(&text, 25);
    assert!(bounded.starts_with("> ```text\n> a\nplain"), "{bounded}");
    assert!(!bounded.contains("\n> ```\n"), "unexpected closer: {bounded}");
    assert_eq!(bounded.matches("```").count(), 1, "{bounded}");
    let notice = bounded.find("… truncated").unwrap();
    let ranges = boss_pr_template::fenced_code_block_ranges(&bounded);
    assert!(
        ranges.iter().all(|r| notice >= r.end || notice < r.start),
        "notice inside code block: {bounded}"
    );
}
