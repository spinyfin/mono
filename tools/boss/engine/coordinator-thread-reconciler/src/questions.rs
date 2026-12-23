//! Whether a reply leaves the owner with something to answer. Deterministic: a
//! question in the closing paragraph, other than a courtesy sign-off.
use super::*;
use boss_protocol::{CoordinatorChatItemKind as ItemKind, CoordinatorChatMessageRole as Role};

const COURTESIES: [&str; 6] = [
    "anything else",
    "does that help",
    "does this help",
    "make sense",
    "any questions",
    "any other questions",
];

pub(super) fn asks_owner(turn: &ImportedHistoryTurn) -> bool {
    turn.items
        .iter()
        .rev()
        .find_map(|item| match &item.item.kind {
            ItemKind::Message(message) if message.role == Role::Coordinator => Some(message.text.as_str()),
            _ => None,
        })
        .is_some_and(closes_with_question)
}

fn closes_with_question(reply: &str) -> bool {
    let mut fenced = false;
    let mut paragraphs: Vec<Vec<&str>> = vec![Vec::new()];
    for line in reply.lines().map(str::trim) {
        if line.starts_with("```") {
            fenced = !fenced;
        } else if line.is_empty() {
            paragraphs.push(Vec::new());
        } else if !fenced && !line.starts_with('>') {
            paragraphs.last_mut().expect("starts non-empty").push(line);
        }
    }
    // Choices listed after a question belong to the paragraph that asks it.
    for paragraph in paragraphs.iter().rev().filter(|p| !p.is_empty()) {
        if paragraph.iter().any(|line| asks(line)) {
            return true;
        }
        if !paragraph.iter().all(|line| is_list_item(line)) {
            return false;
        }
    }
    false
}

fn is_list_item(line: &str) -> bool {
    let numbered = line.trim_start_matches(|c: char| c.is_ascii_digit());
    line.starts_with("- ")
        || line.starts_with("* ")
        || (numbered.len() < line.len() && numbered.starts_with(['.', ')']))
}

fn asks(line: &str) -> bool {
    line.split_inclusive(['.', '!', '?']).any(|sentence| {
        // A `?` inside a word or link is not the end of a sentence.
        let sentence = sentence.to_lowercase();
        let ends_line_or_word = line
            .to_lowercase()
            .split(sentence.as_str())
            .nth(1)
            .is_none_or(|rest| rest.is_empty() || rest.starts_with([' ', ')', '*', '_', '"']));
        sentence.ends_with('?') && ends_line_or_word && !COURTESIES.iter().any(|c| sentence.contains(c))
    })
}
