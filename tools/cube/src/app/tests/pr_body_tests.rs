//! `cube pr update --body-section`: replacing or inserting one `## ` section.

use crate::app::pr_body::{SectionAction, apply_section};

const BODY: &str =
    "## Summary\n\nDoes a thing.\n\n## Evidence\n\nold evidence\n\n### Details\n\nmore\n\n## Notes\n\nlast\n";

fn edit(body: &str, heading: &str, content: &str) -> (String, SectionAction) {
    let edit = apply_section(body, heading, content).expect("apply_section");
    (edit.body, edit.action)
}

#[test]
fn replaces_a_middle_section_and_leaves_the_others_byte_identical() {
    let (body, action) = edit(BODY, "Evidence", "new evidence\n");
    assert_eq!(action, SectionAction::Replaced);
    assert_eq!(
        body,
        "## Summary\n\nDoes a thing.\n\n## Evidence\n\nnew evidence\n\n## Notes\n\nlast\n"
    );
}

#[test]
fn replacement_covers_subsections_up_to_the_next_level_two_heading() {
    let (body, _) = edit(BODY, "Evidence", "x\n");
    assert!(!body.contains("### Details"), "{body}");
    assert!(body.contains("## Notes\n\nlast\n"), "{body}");
}

#[test]
fn replaces_the_first_and_last_sections() {
    let (body, _) = edit(BODY, "Summary", "first\n");
    assert!(body.starts_with("## Summary\n\nfirst\n\n## Evidence\n"), "{body}");

    let (body, action) = edit(BODY, "Notes", "tail");
    assert_eq!(action, SectionAction::Replaced);
    assert!(body.ends_with("more\n\n## Notes\n\ntail\n"), "{body}");
}

#[test]
fn a_level_one_heading_ends_a_section() {
    let body = "## A\n\nold\n\n# Top\n\nkeep\n";
    let (out, _) = edit(body, "A", "new");
    assert_eq!(out, "## A\n\nnew\n\n# Top\n\nkeep\n");
}

#[test]
fn absent_heading_is_appended_after_a_blank_line() {
    let (body, action) = edit("## Summary\n\nDoes a thing.\n", "Evidence", "ran it\n");
    assert_eq!(action, SectionAction::Inserted);
    assert_eq!(body, "## Summary\n\nDoes a thing.\n\n## Evidence\n\nran it\n");
}

#[test]
fn absent_heading_after_a_body_with_no_trailing_newline() {
    let (body, _) = edit("just text", "Evidence", "ran it");
    assert_eq!(body, "just text\n\n## Evidence\n\nran it\n");
}

#[test]
fn empty_body_becomes_just_the_section() {
    for empty in ["", "\n", "  \n\n"] {
        let (body, action) = edit(empty, "Evidence", "ran it\n");
        assert_eq!(action, SectionAction::Inserted, "{empty:?}");
        assert_eq!(body, "## Evidence\n\nran it\n", "{empty:?}");
    }
}

#[test]
fn duplicate_heading_is_refused_and_names_the_lines() {
    let body = "## Evidence\n\na\n\n## Other\n\nb\n\n## Evidence\n\nc\n";
    let err = apply_section(body, "Evidence", "x").unwrap_err().to_string();
    assert!(err.contains("2 `## Evidence` sections"), "{err}");
    assert!(err.contains("lines 1, 9"), "{err}");
}

#[test]
fn headings_inside_code_fences_are_not_sections() {
    let body = "## Summary\n\n```\n## Evidence\nnot a heading\n```\n\n## Evidence\n\nreal\n\n## Notes\n\nn\n";
    let (out, action) = edit(body, "Evidence", "new");
    assert_eq!(action, SectionAction::Replaced);
    assert!(out.contains("```\n## Evidence\nnot a heading\n```"), "{out}");
    assert!(out.contains("## Evidence\n\nnew\n\n## Notes"), "{out}");
}

#[test]
fn a_fenced_heading_does_not_end_the_section() {
    let body = "## Evidence\n\n```\n## Fake\n```\n\n## Notes\n\nn\n";
    let (out, _) = edit(body, "Evidence", "new");
    assert_eq!(out, "## Evidence\n\nnew\n\n## Notes\n\nn\n");
}

#[test]
fn accepts_the_heading_with_its_prefix_and_a_heading_line_in_the_content() {
    let (a, _) = edit(BODY, "## Evidence", "new\n");
    let (b, _) = edit(BODY, "Evidence", "## Evidence\n\nnew\n");
    let (c, _) = edit(BODY, "Evidence", "new\n");
    assert_eq!(a, c);
    assert_eq!(b, c);
}

#[test]
fn applying_the_same_edit_twice_changes_nothing() {
    let (once, _) = edit(BODY, "Evidence", "new\n\nsecond paragraph\n");
    let (twice, action) = edit(&once, "Evidence", "new\n\nsecond paragraph\n");
    assert_eq!(once, twice);
    assert_eq!(action, SectionAction::Replaced);
}

#[test]
fn crlf_bodies_stay_crlf() {
    let body = "## A\r\n\r\nold\r\n\r\n## B\r\n\r\nkeep\r\n";
    let (out, _) = edit(body, "A", "new\nlines\n");
    assert_eq!(out, "## A\r\n\r\nnew\r\nlines\r\n\r\n## B\r\n\r\nkeep\r\n");
}

#[test]
fn rejects_bad_headings_and_empty_content() {
    for bad in ["", "   ", "##", "### Deep", "two\nlines"] {
        assert!(apply_section(BODY, bad, "x").is_err(), "heading {bad:?}");
    }
    for empty in ["", "\n\n", "## Evidence\n\n"] {
        let err = apply_section(BODY, "Evidence", empty).unwrap_err().to_string();
        assert!(err.contains("empty"), "{empty:?}: {err}");
    }
}

#[test]
fn shorter_fences_do_not_expose_literal_headings() {
    let body = "## Summary\n\n````markdown\n```\n## Evidence\n```\n````\n\n## Evidence\n\nold\n";
    let (out, _) = edit(body, "Evidence", "new");
    assert_eq!(out, body.replace("\nold\n", "\nnew\n"));
}

#[test]
fn indented_and_closed_atx_headings_are_recognized() {
    let body = "## Summary\n\nkeep\n\n  ## Evidence ##\n\nold\n\n ## Notes\n\nkeep too\n";
    let (out, _) = edit(body, "Evidence", "new");
    assert_eq!(
        out,
        "## Summary\n\nkeep\n\n## Evidence\n\nnew\n\n ## Notes\n\nkeep too\n"
    );
}

#[test]
fn appending_preserves_existing_trailing_blank_lines() {
    let original = "## Summary\n\nkeep\n\n\n\n";
    let (out, _) = edit(original, "Evidence", "new");
    assert_eq!(out, format!("{original}## Evidence\n\nnew\n"));
}

#[test]
fn tab_indented_backticks_do_not_hide_the_following_section() {
    let body = "## Evidence\n\nold\n\n\t```\n\n## Notes\n\nkeep\n";
    let (out, _) = edit(body, "Evidence", "new");
    assert_eq!(out, "## Evidence\n\nnew\n\n## Notes\n\nkeep\n");
}

#[test]
fn backticks_in_an_info_string_do_not_hide_the_following_section() {
    let body = "## Summary\n\n```example```\n\n## Evidence\n\nkeep this\n";
    let (out, _) = edit(body, "Summary", "new");
    assert_eq!(out, "## Summary\n\nnew\n\n## Evidence\n\nkeep this\n");
}

#[test]
fn tilde_fences_with_backtick_info_preserve_literal_headings() {
    let body = "## Summary\n\n~~~ `example`\n## Evidence\nliteral\n~~~\n\n## Evidence\n\nold\n";
    let (out, _) = edit(body, "Evidence", "new");
    assert_eq!(out, body.replace("\nold\n", "\nnew\n"));
}

#[test]
fn an_empty_heading_still_ends_a_section() {
    let body = "## Evidence\n\nold\n\n##\n\nkeep\n";
    let (out, _) = edit(body, "Evidence", "new");
    assert_eq!(out, "## Evidence\n\nnew\n\n##\n\nkeep\n");
}

#[test]
fn list_item_fences_preserve_following_sections_and_allow_editing_them() {
    for item in [
        "- ```text\n  sample\n  ```",
        "1. ```text\n   sample\n   ```",
        "- outer\n  - ~~~text\n    ## Evidence\n    ~~~",
        "- item\n\n  ```text\n  sample\n  ```",
        "- ```text\n  sample", // Leaving a container ends its unclosed fence.
        "> ```text\n> sample\n> ```",
    ] {
        let prefix = format!("## Summary\n\n{item}\n\n");
        let evidence = "## Evidence\n\nkeep\n";
        let original = format!("{prefix}{evidence}");
        let (summary, action) = edit(&original, "Summary", "new");
        assert_eq!(action, SectionAction::Replaced);
        assert_eq!(summary, format!("## Summary\n\nnew\n\n{evidence}"), "{item}");
        let (updated, action) = edit(&original, "Evidence", "new");
        assert_eq!(action, SectionAction::Replaced);
        assert_eq!(updated, format!("{prefix}## Evidence\n\nnew\n"), "{item}");
    }
}
