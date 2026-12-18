//! Deterministic edits to a PR body: replace or insert one `## <heading>`
//! section without touching the rest.
//!
//! The edit is textual and line-based. A section starts at a level-2 ATX
//! heading line whose text equals the requested heading and runs to the next
//! heading of level 1 or 2 (deeper headings belong to the section) or the
//! end of the body. Headings inside fenced code blocks are not headings.
//! Everything outside the section is returned byte-for-byte, except that a
//! single blank line separates the edited section from what follows it.

use crate::app::errors::{CubeError, Result};

/// What [`apply_section`] did to the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SectionAction {
    /// The heading existed; its content was replaced.
    Replaced,
    /// The heading was absent; the section was appended at the end.
    Inserted,
}

impl SectionAction {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Replaced => "replaced",
            Self::Inserted => "inserted",
        }
    }
}

/// The outcome of [`apply_section`].
#[derive(Debug, PartialEq, Eq)]
pub(super) struct SectionEdit {
    /// The full edited body.
    pub(super) body: String,
    pub(super) action: SectionAction,
    /// The heading text as matched, without its `## ` prefix.
    pub(super) heading: String,
}

/// Replace the `## <heading>` section of `body` with `content`, or append it
/// when the heading is absent.
///
/// `heading` may be given with or without its `## ` prefix. `content` is the
/// text under the heading; a leading `## <heading>` line in it is dropped so
/// either form of section file works. Errors when the heading is empty, when
/// `content` is empty, or when the heading appears more than once in `body`
/// (editing one of several would be a guess).
pub(super) fn apply_section(body: &str, heading: &str, content: &str) -> Result<SectionEdit> {
    let heading = normalize_heading(heading)?;
    let content = normalize_content(content, &heading)?;
    let eol = if body.contains("\r\n") { "\r\n" } else { "\n" };
    let section = render_section(&heading, &content, eol);

    let lines: Vec<&str> = body.split_inclusive('\n').collect();
    let headings = scan_headings(&lines);
    let matches: Vec<usize> = headings
        .iter()
        .filter(|h| h.level == 2 && h.text == heading)
        .map(|h| h.line)
        .collect();

    match matches.as_slice() {
        [] => Ok(SectionEdit {
            body: append_section(body, &section, eol),
            action: SectionAction::Inserted,
            heading,
        }),
        [start] => {
            let end = headings
                .iter()
                .find(|h| h.line > *start && h.level <= 2)
                .map_or(lines.len(), |h| h.line);
            let mut out = lines[..*start].concat();
            out.push_str(&section);
            if end < lines.len() {
                out.push_str(eol);
                out.push_str(&lines[end..].concat());
            }
            Ok(SectionEdit {
                body: out,
                action: SectionAction::Replaced,
                heading,
            })
        }
        many => Err(CubeError::InvalidArgument(format!(
            "the PR body has {} `## {heading}` sections (lines {}); refusing to guess which one to \
             replace. Remove the duplicates or edit the body with --body-file.",
            many.len(),
            many.iter().map(|l| (l + 1).to_string()).collect::<Vec<_>>().join(", "),
        ))),
    }
}

fn normalize_heading(heading: &str) -> Result<String> {
    let trimmed = heading.trim();
    let text = match trimmed.strip_prefix("##") {
        Some(rest) if rest.starts_with([' ', '\t']) => rest.trim(),
        _ => trimmed,
    };
    if text.is_empty() {
        return Err(CubeError::InvalidArgument(
            "--body-section needs a non-empty heading".to_string(),
        ));
    }
    if text.contains(['\n', '\r']) {
        return Err(CubeError::InvalidArgument(
            "--body-section heading must be a single line".to_string(),
        ));
    }
    if text.starts_with('#') {
        return Err(CubeError::InvalidArgument(format!(
            "--body-section edits level-2 (`## `) sections only; got `{text}`"
        )));
    }
    Ok(text.to_string())
}

/// Section content as lines: leading/trailing blank lines and a leading
/// `## <heading>` line dropped, line endings normalized away.
fn normalize_content(content: &str, heading: &str) -> Result<Vec<String>> {
    let mut lines: Vec<&str> = content.lines().collect();
    trim_blank_edges(&mut lines);
    if lines
        .first()
        .and_then(|l| parse_heading(l))
        .is_some_and(|(level, text)| level == 2 && text == heading)
    {
        lines.remove(0);
        trim_blank_edges(&mut lines);
    }
    if lines.is_empty() {
        return Err(CubeError::InvalidArgument(format!(
            "the content for section `## {heading}` is empty; refusing to blank a section"
        )));
    }
    Ok(lines.into_iter().map(str::to_string).collect())
}

fn trim_blank_edges(lines: &mut Vec<&str>) {
    while lines.first().is_some_and(|l| l.trim().is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|l| l.trim().is_empty()) {
        lines.pop();
    }
}

fn render_section(heading: &str, content: &[String], eol: &str) -> String {
    let mut out = format!("## {heading}{eol}{eol}");
    for line in content {
        out.push_str(line);
        out.push_str(eol);
    }
    out
}

fn append_section(body: &str, section: &str, eol: &str) -> String {
    if body.trim().is_empty() {
        return section.to_string();
    }
    let mut out = body.to_string();
    if !out.ends_with(eol) {
        out.push_str(eol);
    }
    if !out.ends_with(&format!("{eol}{eol}")) {
        out.push_str(eol);
    }
    out.push_str(section);
    out
}

struct HeadingLine {
    line: usize,
    level: usize,
    text: String,
}

/// Every ATX heading outside a fenced code block, in order.
fn scan_headings(lines: &[&str]) -> Vec<HeadingLine> {
    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for (index, raw) in lines.iter().enumerate() {
        let line = raw.trim_end_matches(['\r', '\n']);
        if let Some((marker, length)) = fence_marker(line) {
            match fence {
                None => fence = Some((marker, length)),
                Some((open, minimum))
                    if open == marker
                        && length >= minimum
                        && line.trim_start().trim_start_matches(marker).trim().is_empty() =>
                {
                    fence = None;
                }
                Some(_) => {}
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if let Some((level, text)) = parse_heading(line) {
            out.push(HeadingLine {
                line: index,
                level,
                text,
            });
        }
    }
    out
}

/// The fence character when `line` opens or closes a fenced code block.
fn fence_marker(line: &str) -> Option<(char, usize)> {
    let trimmed = line.trim_start();
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let marker = trimmed.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let length = trimmed.chars().take_while(|c| *c == marker).count();
    (length >= 3).then_some((marker, length))
}

/// `(level, text)` of an ATX heading line, `None` for any other line.
fn parse_heading(line: &str) -> Option<(usize, String)> {
    let line = line.trim_end_matches(['\r', '\n']);
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    let line = trimmed;
    let level = line.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = &line[level..];
    if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
        return None;
    }
    let text = rest.trim();
    let without_closing = text.trim_end_matches('#');
    let text = if without_closing.ends_with([' ', '\t']) {
        without_closing.trim_end()
    } else {
        text
    };
    Some((level, text.to_string()))
}
