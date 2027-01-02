use super::*;

fn tick(text: &str, line: u32) -> String {
    set_checked(text, text, line, true).unwrap().unwrap()
}

fn lines_with_boxes(text: &str) -> Vec<u32> {
    Checklist::parse(text).items.iter().map(|item| item.line).collect()
}

#[test]
fn changes_only_the_character_between_the_brackets() {
    let text = "Setup é\r\n\r\n- [ ] one `code` [link](https://example.com)\r\n* [X] two\r\n1. [ ] three\r\n";
    assert_eq!(
        tick(text, 3),
        "Setup é\r\n\r\n- [x] one `code` [link](https://example.com)\r\n* [X] two\r\n1. [ ] three\r\n"
    );
    assert_eq!(
        set_checked(text, text, 4, false).unwrap().unwrap(),
        "Setup é\r\n\r\n- [ ] one `code` [link](https://example.com)\r\n* [ ] two\r\n1. [ ] three\r\n"
    );
}

#[test]
fn an_item_already_in_that_state_is_left_alone() {
    let text = "- [x] one\n- [ ] two\n";
    assert_eq!(set_checked(text, text, 1, true), Ok(None));
    assert_eq!(set_checked(text, text, 2, false), Ok(None));
}

#[test]
fn only_the_clicked_one_of_two_identical_lines_changes() {
    let text = "- [ ] restart\n- [ ] restart\n";
    assert_eq!(tick(text, 2), "- [ ] restart\n- [x] restart\n");
    assert_eq!(tick(text, 1), "- [x] restart\n- [ ] restart\n");
}

#[test]
fn a_box_ticked_elsewhere_keeps_identical_lines_apart() {
    let seen = "- [ ] restart\n- [ ] restart\n";
    let current = "- [x] restart\n- [ ] restart\n";
    assert_eq!(
        set_checked(current, seen, 2, true),
        Ok(Some("- [x] restart\n- [x] restart\n".to_owned()))
    );
    // The box that was clicked is already ticked: nothing to do.
    assert_eq!(set_checked(current, seen, 1, true), Ok(None));
}

#[test]
fn follows_the_item_when_text_around_it_moves() {
    let seen = "- [ ] one\n- [ ] two\n";
    let current = "A note added by someone else.\n\n- [ ] zero\n- [ ] one\n- [ ] two\n";
    assert_eq!(
        set_checked(current, seen, 2, true),
        Ok(Some(
            "A note added by someone else.\n\n- [ ] zero\n- [ ] one\n- [x] two\n".to_owned()
        ))
    );
}

#[test]
fn renumbering_an_ordered_list_keeps_the_item() {
    let seen = "1. [ ] one\n2. [ ] two\n";
    let current = "1. [ ] zero\n2. [ ] one\n3. [ ] two\n";
    assert_eq!(
        set_checked(current, seen, 2, true),
        Ok(Some("1. [ ] zero\n2. [ ] one\n3. [x] two\n".to_owned()))
    );
}

#[test]
fn refuses_when_the_clicked_item_was_reworded_or_removed() {
    let seen = "- [ ] delete the\n  staging database\n- [ ] two\n";
    let reworded = "- [ ] delete the\n  production database\n- [ ] two\n";
    assert_eq!(set_checked(reworded, seen, 1, true), Err(Refusal::Changed));
    assert_eq!(set_checked("- [ ] two\n", seen, 1, true), Err(Refusal::Changed));
    assert_eq!(set_checked("", seen, 1, true), Err(Refusal::Changed));
}

#[test]
fn refuses_when_identical_items_cannot_be_told_apart_after_an_edit() {
    let seen = "- [ ] restart\n- [ ] restart\n";
    let current = "Edited.\n\n- [ ] restart\n- [ ] restart\n";
    assert_eq!(set_checked(current, seen, 2, true), Err(Refusal::Changed));
    // One of the two was removed: still no way to know which was clicked.
    assert_eq!(set_checked("- [ ] restart\n", seen, 2, true), Err(Refusal::Changed));
}

#[test]
fn headings_and_parents_tell_identical_items_apart() {
    let seen = "## Mac\n- [ ] restart\n## Phone\n- [ ] restart\n";
    let current = "Edited.\n\n## Mac\n- [ ] restart\n## Phone\n- [ ] restart\n";
    assert_eq!(
        set_checked(current, seen, 4, true),
        Ok(Some(
            "Edited.\n\n## Mac\n- [ ] restart\n## Phone\n- [x] restart\n".to_owned()
        ))
    );

    let seen = "- [ ] mac\n  - [ ] restart\n- [ ] phone\n  - [ ] restart\n";
    let current = "Edited.\n\n- [x] mac\n  - [ ] restart\n- [ ] phone\n  - [ ] restart\n";
    assert_eq!(
        set_checked(current, seen, 4, true),
        Ok(Some(
            "Edited.\n\n- [x] mac\n  - [ ] restart\n- [ ] phone\n  - [x] restart\n".to_owned()
        ))
    );
}

#[test]
fn nested_and_quoted_items_are_items() {
    let text = "- [ ] parent\n  - [ ] child\n    1. [ ] grandchild\n- plain\n  - [ ] under plain\n\n> - [ ] quoted\n";
    assert_eq!(lines_with_boxes(text), [1, 2, 3, 5, 7]);
    assert_eq!(tick(text, 3).lines().nth(2), Some("    1. [x] grandchild"));
    assert_eq!(tick(text, 2).lines().next(), Some("- [ ] parent"));
    assert_eq!(tick(text, 7).lines().nth(6), Some("> - [x] quoted"));
}

#[test]
fn brackets_that_are_not_task_markers_are_not_items() {
    let text = "```\n- [ ] fenced\n```\n\n    - [ ] indented code\n\n- `[ ]` inline code\n- \\[ ] escaped\n- see [ ] later\n[ ] no list\n- [ ] real\n";
    assert_eq!(lines_with_boxes(text), [11]);
    assert_eq!(set_checked(text, text, 2, true), Err(Refusal::NoItem));
    assert_eq!(set_checked(text, text, 5, true), Err(Refusal::NoItem));
    assert_eq!(set_checked(text, text, 7, true), Err(Refusal::NoItem));
}

#[test]
fn a_box_with_a_link_or_code_after_it_is_an_item() {
    let text = "- [ ] `bazel test`\n- [ ] [docs](https://example.com)\n- [ ] **bold**\n";
    assert_eq!(lines_with_boxes(text), [1, 2, 3]);
}
