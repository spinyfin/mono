//! Task-list items (`- [ ]` / `- [x]`) in a Markdown description.
//!
//! The Markdown is the only record of what is ticked. [`set_checked`] changes
//! the one character between an item's brackets and nothing else. The caller
//! names the item by the line it was on in the text it was showing, so an edit
//! made in the meantime is either followed to the same item or refused.

use std::ops::Range;

use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Why an item could not be ticked. The description is left alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The text the caller was showing has no task-list item on that line.
    NoItem,
    /// The description has changed and the item cannot be told apart in it.
    Changed,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NoItem => "There is no checklist item on that line. Nothing was changed.",
            Self::Changed => "The description changed since you opened it. Nothing was ticked; check it and try again.",
        })
    }
}

impl std::error::Error for Refusal {}

/// Set the item that `seen` has on `line` (1-based, the line holding its
/// brackets) to `checked` in `current`.
///
/// Returns the new description, or `None` when the item is already in that
/// state. When `current` differs from `seen` by more than ticked boxes, the
/// item must be the only one in both texts with its headings, parent items and
/// own text.
pub fn set_checked(current: &str, seen: &str, line: u32, checked: bool) -> Result<Option<String>, Refusal> {
    let before = Checklist::parse(seen);
    let index = before
        .items
        .iter()
        .position(|item| item.line == line)
        .ok_or(Refusal::NoItem)?;
    let now = Checklist::parse(current);
    let item = if now.unticked == before.unticked {
        now.items.get(index).ok_or(Refusal::Changed)?
    } else {
        let identity = &before.items[index].identity;
        before.only(identity).ok_or(Refusal::Changed)?;
        now.only(identity).ok_or(Refusal::Changed)?
    };
    if item.checked == checked {
        return Ok(None);
    }
    let mut next = current.to_owned();
    next.replace_range(item.mark..item.mark + 1, if checked { "x" } else { " " });
    Ok(Some(next))
}

/// What makes an item the same item after the text around it moved.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    /// Enclosing headings, outermost first.
    headings: Vec<String>,
    /// Text of the enclosing list items, outermost first.
    ancestors: Vec<String>,
    /// The item's own text, without the lists nested in it.
    text: String,
}

struct Item {
    line: u32,
    checked: bool,
    /// Byte offset of the character between the brackets.
    mark: usize,
    identity: Identity,
}

struct Checklist {
    items: Vec<Item>,
    /// The text with every box unticked, to compare two versions.
    unticked: String,
}

/// A list item as the parser saw it, task or not.
struct Frame {
    range: Range<usize>,
    parent: Option<usize>,
    lists: Vec<Range<usize>>,
    mark: Option<(usize, bool)>,
    headings: Vec<String>,
}

impl Checklist {
    fn parse(markdown: &str) -> Self {
        let frames = frames(markdown);
        let mut unticked = markdown.to_owned();
        for (mark, _) in frames.iter().filter_map(|frame| frame.mark) {
            // A mark is one ASCII byte, so offsets stay valid.
            unticked.replace_range(mark..mark + 1, " ");
        }
        let texts: Vec<String> = frames.iter().map(|frame| own_text(&unticked, frame)).collect();
        let items = frames
            .iter()
            .enumerate()
            .filter_map(|(index, frame)| {
                let (mark, checked) = frame.mark?;
                let mut ancestors = Vec::new();
                let mut parent = frame.parent;
                while let Some(above) = parent {
                    ancestors.push(texts[above].clone());
                    parent = frames[above].parent;
                }
                ancestors.reverse();
                Some(Item {
                    line: line_of(markdown, mark),
                    checked,
                    mark,
                    identity: Identity {
                        headings: frame.headings.clone(),
                        ancestors,
                        text: texts[index].clone(),
                    },
                })
            })
            .collect();
        Self { items, unticked }
    }

    /// The one item with this identity, if there is exactly one.
    fn only(&self, identity: &Identity) -> Option<&Item> {
        let mut found = self.items.iter().filter(|item| &item.identity == identity);
        found.next().filter(|_| found.next().is_none())
    }
}

fn frames(markdown: &str) -> Vec<Frame> {
    let mut frames: Vec<Frame> = Vec::new();
    let mut open: Vec<usize> = Vec::new();
    let mut headings: Vec<(HeadingLevel, String)> = Vec::new();
    for (event, range) in Parser::new_ext(markdown, Options::ENABLE_TASKLISTS).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                headings.retain(|(above, _)| *above < level);
                headings.push((level, squash(&markdown[range])));
            }
            Event::Start(Tag::Item) => {
                frames.push(Frame {
                    range,
                    parent: open.last().copied(),
                    lists: Vec::new(),
                    mark: None,
                    headings: headings.iter().map(|(_, text)| text.clone()).collect(),
                });
                open.push(frames.len() - 1);
            }
            Event::End(TagEnd::Item) => {
                open.pop();
            }
            Event::Start(Tag::List(_)) => {
                if let Some(&item) = open.last() {
                    frames[item].lists.push(range);
                }
            }
            Event::TaskListMarker(checked) => {
                if let Some(&item) = open.last() {
                    frames[item].mark = Some((range.start + 1, checked));
                }
            }
            _ => {}
        }
    }
    frames
}

/// The item's text without its list marker, box and nested lists. The marker is
/// left out so renumbering an ordered list does not make an item a new one.
fn own_text(unticked: &str, frame: &Frame) -> String {
    let mut text = String::new();
    let mut from = frame.range.start;
    for list in &frame.lists {
        if list.start >= from {
            text.push_str(&unticked[from..list.start]);
            from = list.end;
        }
    }
    if frame.range.end > from {
        text.push_str(&unticked[from..frame.range.end]);
    }
    let text = text.trim_start().trim_start_matches(|c: char| c.is_ascii_digit());
    let text = text
        .strip_prefix(['-', '*', '+', '.', ')'])
        .unwrap_or(text)
        .trim_start();
    squash(text.strip_prefix("[ ]").unwrap_or(text))
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 1-based line of a byte offset. `\n`, `\r\n` and a lone `\r` end a line.
fn line_of(markdown: &str, offset: usize) -> u32 {
    let bytes = markdown.as_bytes();
    let ends = (0..offset)
        .filter(|&at| bytes[at] == b'\n' || (bytes[at] == b'\r' && bytes.get(at + 1) != Some(&b'\n')))
        .count();
    u32::try_from(ends + 1).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests;
