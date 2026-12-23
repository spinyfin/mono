//! Path validation, complete-hunk validation, finding anchor parsing, and
//! line-numbered diff hunk selection.

use std::fmt::Write as _;

use boss_engine_unified_patch::{HunkHeader, normalize, parse_hunk_header};

use crate::packet::{AnchoredHunk, FileHunkState};

/// Context lines around a cited line anchor when matching nearby diff hunks.
const ANCHOR_MATCH_MARGIN_LINES: u64 = 5;

/// True when `sha` is a safe commit hash (7..=64 ASCII hex digits).
pub fn is_valid_commit_sha(sha: &str) -> bool {
    let len = sha.len();
    (7..=64).contains(&len) && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// True when `path` is a safe repository-relative file path with no control
/// characters, absolute prefix, backslashes, or `.` / `..` segments.
pub fn is_trusted_repo_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|part| !part.is_empty() && part != "." && part != "..")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct LocationAnchors {
    line_ranges: Vec<(u64, u64)>,
    symbols: Vec<String>,
}

impl LocationAnchors {
    fn is_empty(&self) -> bool {
        self.line_ranges.is_empty() && self.symbols.is_empty()
    }
}

/// Extract explicit line anchors (`L42`, `~L42`, `L42-L58`, `line 42`,
/// `lines 42-58`, `:42`, `:42-58`) and symbol tokens from a finding's
/// `location` string.
fn parse_location_anchors(location: Option<&str>) -> LocationAnchors {
    let Some(raw) = location.map(str::trim).filter(|s| !s.is_empty()) else {
        return LocationAnchors::default();
    };
    let mut ranges = Vec::new();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        // Match `~L<num>`, `L<num>`, `: <num>`/`:<num>`, or `line <num>` / `lines <num>`.
        let line_num_start = if (bytes[i] == b'L' || bytes[i] == b'l')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
        {
            if i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
                Some(i + 1)
            } else {
                None
            }
        } else if bytes[i] == b'~' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            Some(i + 1)
        } else if bytes[i] == b':' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit() {
            // Avoid `::` Rust paths.
            if i > 0 && bytes[i - 1] == b':' {
                None
            } else {
                Some(i + 1)
            }
        } else {
            let tail = &bytes[i..];
            let word = if tail.get(..5).is_some_and(|s| s.eq_ignore_ascii_case(b"lines")) {
                Some(5)
            } else if tail.get(..4).is_some_and(|s| s.eq_ignore_ascii_case(b"line")) {
                Some(4)
            } else {
                None
            };
            if let Some(wlen) = word
                && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_')
            {
                let mut k = i + wlen;
                while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'~') {
                    k += 1;
                }
                if k < bytes.len() && (bytes[k] == b'L' || bytes[k] == b'l') {
                    k += 1;
                }
                if k < bytes.len() && bytes[k].is_ascii_digit() {
                    Some(k)
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some(start_idx) = line_num_start {
            let (first, next_idx) = parse_u64_at(raw, start_idx);
            i = next_idx;
            if let Some(start_line) = first.filter(|&n| n > 0) {
                let mut end_line = start_line;
                // Check for `-<m>`, `–<m>`, `..=<m>`, `..<m>`, optionally with `L`.
                let rest = &raw[i..];
                let sep_len = if rest.starts_with('-') {
                    Some(1)
                } else if rest.starts_with('–') {
                    Some('–'.len_utf8())
                } else if rest.starts_with("..=") {
                    Some(3)
                } else if rest.starts_with("..") {
                    Some(2)
                } else {
                    None
                };
                if let Some(slen) = sep_len {
                    let mut k = i + slen;
                    if k < bytes.len() && (bytes[k] == b'L' || bytes[k] == b'l') {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k].is_ascii_digit() {
                        let (second, after_second) = parse_u64_at(raw, k);
                        if let Some(second_val) = second.filter(|&n| n >= start_line) {
                            end_line = second_val;
                            i = after_second;
                        }
                    }
                }
                ranges.push((start_line, end_line));
            }
            continue;
        }
        i += raw[i..].chars().next().map_or(1, char::len_utf8);
    }

    let mut symbols = Vec::new();
    for token in raw.split(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
        if token.len() >= 3
            && !matches!(
                token.to_ascii_lowercase().as_str(),
                "fn" | "pub" | "mod" | "let" | "line" | "lines" | "struct" | "enum" | "impl" | "near" | "around"
            )
            && !token.bytes().all(|b| b.is_ascii_digit())
            && !((token.starts_with('L') || token.starts_with('l')) && token[1..].bytes().all(|b| b.is_ascii_digit()))
            && !symbols.iter().any(|s| s == token)
        {
            symbols.push(token.to_owned());
        }
    }

    LocationAnchors {
        line_ranges: ranges,
        symbols,
    }
}

fn parse_u64_at(text: &str, start: usize) -> (Option<u64>, usize) {
    let bytes = text.as_bytes();
    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_digit() {
        end += 1;
    }
    if end == start {
        return (None, start);
    }
    (text[start..end].parse::<u64>().ok(), end)
}

#[derive(Debug, Clone)]
struct ParsedHunk {
    old_span: (u64, u64),
    new_span: (u64, u64),
    header_line: String,
    heading: String,
    raw_lines: Vec<String>,
}

impl ParsedHunk {
    fn span_for_matching(&self, deleted_file: bool) -> (u64, u64) {
        let (old_start, old_count) = self.old_span;
        let (new_start, new_count) = self.new_span;
        if deleted_file || (new_count == 0 && old_count > 0) {
            let start = old_start.max(1);
            let end = old_start.saturating_add(old_count.saturating_sub(1)).max(start);
            (start, end)
        } else {
            let start = new_start.max(1);
            let end = new_start.saturating_add(new_count.saturating_sub(1)).max(start);
            (start, end)
        }
    }

    fn matches_line_range(&self, range: (u64, u64), deleted_file: bool) -> bool {
        let (h_start, h_end) = self.span_for_matching(deleted_file);
        let q_start = range.0.saturating_sub(ANCHOR_MATCH_MARGIN_LINES);
        let q_end = range.1.saturating_add(ANCHOR_MATCH_MARGIN_LINES);
        h_start <= q_end && q_start <= h_end
    }

    fn matches_symbol(&self, symbol: &str) -> bool {
        self.heading.contains(symbol) || self.raw_lines.iter().any(|line| line.contains(symbol))
    }

    fn to_anchored_hunk(&self, deleted_file: bool) -> AnchoredHunk {
        let (old_start, old_count) = self.old_span;
        let (new_start, new_count) = self.new_span;
        let use_old_side = deleted_file || (new_start == 0 && new_count == 0);
        let anchor_label = if use_old_side {
            let end = old_start.saturating_add(old_count.saturating_sub(1));
            if old_count <= 1 {
                format!("merge-base L{old_start}")
            } else {
                format!("merge-base L{old_start}-L{end}")
            }
        } else if new_count == 0 {
            let old_end = old_start.saturating_add(old_count.saturating_sub(1));
            format!("reviewed commit after L{new_start} (removed merge-base L{old_start}-L{old_end})",)
        } else {
            let end = new_start.saturating_add(new_count.saturating_sub(1));
            if new_count == 1 {
                format!("reviewed commit L{new_start}")
            } else {
                format!("reviewed commit L{new_start}-L{end}")
            }
        };

        let mut numbered = String::new();
        let _ = writeln!(numbered, "{}", self.header_line);
        let mut next_line = if use_old_side { old_start } else { new_start };
        for line in &self.raw_lines {
            let first = line.as_bytes().first().copied();
            if first == Some(b'\\') {
                let _ = writeln!(numbered, "      | {line}");
                continue;
            }
            let on_anchored_side = match first {
                Some(b'+') => !use_old_side,
                Some(b'-') => use_old_side,
                _ => true,
            };
            if on_anchored_side {
                let _ = writeln!(numbered, "{next_line:>5} | {line}");
                next_line = next_line.saturating_add(1);
            } else {
                let marker = if first == Some(b'-') { "    -" } else { "     " };
                let _ = writeln!(numbered, "{marker} | {line}");
            }
        }
        AnchoredHunk {
            anchor_label,
            numbered_diff: numbered.trim_end_matches('\n').to_owned(),
        }
    }
}

fn split_validated_hunks(patch: &str) -> Result<Vec<ParsedHunk>, &'static str> {
    normalize(patch, None).map_err(|_| "unified patch failed complete-hunk validation")?;
    let mut hunks = Vec::new();
    let mut current: Option<ParsedHunk> = None;
    for raw in patch.split_inclusive('\n') {
        let line = raw.strip_suffix('\n').unwrap_or(raw);
        let structural = line.strip_suffix('\r').unwrap_or(line);
        if let Some(HunkHeader {
            old_start,
            old_count,
            new_start,
            new_count,
            heading,
        }) = parse_hunk_header(structural).map_err(|_| "malformed unified hunk header")?
        {
            if let Some(prev) = current.take() {
                hunks.push(prev);
            }
            current = Some(ParsedHunk {
                old_span: (old_start, old_count),
                new_span: (new_start, new_count),
                header_line: structural.to_owned(),
                heading: heading.to_owned(),
                raw_lines: Vec::new(),
            });
        } else if let Some(active) = current.as_mut() {
            active.raw_lines.push(structural.to_owned());
        }
    }
    if let Some(last) = current {
        hunks.push(last);
    }
    if hunks.is_empty() {
        return Err("unified patch contained zero hunks");
    }
    Ok(hunks)
}

/// Validate `patch` and select the hunks relevant to `locations` (one optional
/// location string per finding referencing this file). Deduplicates hunks when
/// multiple findings target the same file.
pub fn select_affected_file_hunks(patch: &str, deleted_file: bool, locations: &[Option<&str>]) -> FileHunkState {
    let parsed_hunks = match split_validated_hunks(patch) {
        Ok(hunks) => hunks,
        Err(reason) => {
            return FileHunkState::Untrusted {
                reason: reason.to_owned(),
            };
        }
    };

    let mut selected = vec![false; parsed_hunks.len()];
    let mut unmatched_locations: Vec<String> = Vec::new();
    let mut had_any_anchor = false;
    let mut unanchored_count = 0usize;

    for loc in locations {
        let anchors = parse_location_anchors(*loc);
        if anchors.is_empty() {
            unanchored_count += 1;
            continue;
        }
        had_any_anchor = true;
        let mut matched_any = false;
        if !anchors.line_ranges.is_empty() {
            for (idx, hunk) in parsed_hunks.iter().enumerate() {
                if anchors
                    .line_ranges
                    .iter()
                    .any(|&range| hunk.matches_line_range(range, deleted_file))
                {
                    selected[idx] = true;
                    matched_any = true;
                }
            }
        }
        if !matched_any && !anchors.symbols.is_empty() {
            for (idx, hunk) in parsed_hunks.iter().enumerate() {
                if anchors.symbols.iter().any(|sym| hunk.matches_symbol(sym)) {
                    selected[idx] = true;
                    matched_any = true;
                }
            }
        }
        if !matched_any && let Some(raw_loc) = loc.map(str::trim).filter(|s| !s.is_empty()) {
            if !unmatched_locations.iter().any(|existing| existing == raw_loc) {
                unmatched_locations.push(raw_loc.to_owned());
            }
            // Fall back to showing the file's changed hunks while explicitly
            // noting that the cited anchor lies outside the changed hunks.
            selected.fill(true);
        }
    }

    if !had_any_anchor {
        return FileHunkState::Unavailable {
            reason: "no line or symbol anchor cited for this file; inspect it directly instead of inlining all hunks"
                .to_owned(),
        };
    }

    let hunks: Vec<AnchoredHunk> = parsed_hunks
        .iter()
        .enumerate()
        .filter(|(idx, _)| selected[*idx])
        .map(|(_, hunk)| hunk.to_anchored_hunk(deleted_file))
        .collect();

    let mut notes: Vec<String> = Vec::new();
    if !unmatched_locations.is_empty() {
        notes.push(format!(
            "cited location ({}) is outside the changed diff hunks; showing this file's changed hunk(s) at the reviewed commit",
            unmatched_locations.join("; ")
        ));
    }
    if unanchored_count > 0 {
        notes.push(format!(
            "{unanchored_count} of the {} findings on this file cite no line or symbol anchor, so the hunks shown may not cover them; check those in the file directly",
            locations.len()
        ));
    }
    let outside_hunks_note = (!notes.is_empty()).then(|| notes.join(". "));

    FileHunkState::Available {
        hunks,
        outside_hunks_note,
    }
}
