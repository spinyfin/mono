//! Compare authored lines, rather than treating an unmatched PR hunk as changed in full.
use super::{ChangedLineSpan, PositionedHunk};
use boss_engine_unified_patch::parse_hunk_header;

pub(super) enum BaseLineMap {
    /// `before.merge_base == after.merge_base`, or `current_main` confirmed
    /// the file did not change between the two merge bases.
    Identity,
    /// `current_main` provided positioned hunks for this file between
    /// `before.merge_base` and `after.merge_base`.
    Hunks(Vec<PositionedHunk>),
    /// Merge bases differ and we lack usable `current_main` patch evidence
    /// for this file.
    Unavailable,
}

impl BaseLineMap {
    pub(super) fn project(&self, approved_base_line: u64) -> Option<u64> {
        if approved_base_line == 0 {
            return Some(0);
        }
        match self {
            Self::Identity => Some(approved_base_line),
            Self::Hunks(hunks) => Some(project_old_to_new(approved_base_line, hunks)),
            Self::Unavailable => None,
        }
    }
}

pub(super) struct LineScopeResult {
    pub changed_spans: Vec<ChangedLineSpan>,
    pub whole_file: bool,
}

struct Line<'a> {
    text: &'a str,
    new_line: u64,
    old_line: u64,
    hunk: usize,
}

fn lines<'a>(hunks: &'a [PositionedHunk], matched: &[bool]) -> Vec<Line<'a>> {
    let mut out = Vec::new();
    for (hunk, patch) in hunks.iter().enumerate() {
        if matched.get(hunk).copied().unwrap_or(false) {
            continue;
        }
        let mut raw = patch.raw.lines();
        let header = parse_hunk_header(raw.next().unwrap_or_default())
            .ok()
            .flatten()
            .unwrap();
        let (mut old_line, mut new_line) = (header.old_start, header.new_start.max(1));
        for text in raw {
            match text.as_bytes().first() {
                Some(b'+') | Some(b'-') => {
                    out.push(Line {
                        text,
                        new_line,
                        old_line,
                        hunk,
                    });
                    if text.starts_with('+') {
                        new_line += 1;
                    } else {
                        old_line += 1;
                    }
                }
                Some(b' ') => {
                    old_line += 1;
                    new_line += 1;
                }
                _ => {}
            }
        }
    }
    out
}

fn project_old_to_new(old_line: u64, hunks: &[PositionedHunk]) -> u64 {
    if old_line == 0 {
        return 0;
    }
    let mut offset = 0i128;
    for hunk in hunks {
        let Some(header) = parse_hunk_header(hunk.raw.lines().next().unwrap_or_default())
            .ok()
            .flatten()
        else {
            continue;
        };
        if header.old_count == 0 {
            if old_line <= header.old_start {
                break;
            }
            offset = i128::from(header.new_start) + i128::from(header.new_count) - 1 - i128::from(header.old_start);
            continue;
        }
        if old_line < header.old_start {
            break;
        }
        let (mut old, mut new) = (header.old_start, header.new_start.max(1));
        for line in hunk.raw.lines().skip(1) {
            if !line.starts_with('+') && old >= old_line {
                return new.max(1);
            }
            match line.as_bytes().first() {
                Some(b' ') => {
                    old += 1;
                    new += 1;
                }
                Some(b'-') => old += 1,
                Some(b'+') => new += 1,
                _ => {}
            }
        }
        offset = i128::from(new) - i128::from(old);
    }
    (i128::from(old_line) + offset).max(1) as u64
}

fn lines_match(b: &Line<'_>, a: &Line<'_>, base_map: &BaseLineMap) -> bool {
    b.text == a.text && base_map.project(b.old_line) == Some(a.old_line)
}

// Hirschberg LCS keeps auxiliary memory linear even when repairs touch
// widely separated lines in a large PR-added file.
fn lcs_row(before: &[Line<'_>], after: &[Line<'_>], base_map: &BaseLineMap, reverse: bool) -> Vec<usize> {
    let mut row = vec![0; after.len() + 1];
    for i in 0..before.len() {
        let mut diagonal = 0;
        for j in 0..after.len() {
            let prior = row[j + 1];
            let (bi, aj) = if reverse {
                (before.len() - 1 - i, after.len() - 1 - j)
            } else {
                (i, j)
            };
            row[j + 1] = if lines_match(&before[bi], &after[aj], base_map) {
                diagonal + 1
            } else {
                row[j + 1].max(row[j])
            };
            diagonal = prior;
        }
    }
    row
}

fn matches(
    before: &[Line<'_>],
    after: &[Line<'_>],
    base_map: &BaseLineMap,
    bi: usize,
    aj: usize,
    out: &mut Vec<(usize, usize)>,
) {
    if before.is_empty() || after.is_empty() {
        return;
    }
    if before.len() == 1 {
        if let Some(j) = after.iter().position(|line| lines_match(&before[0], line, base_map)) {
            out.push((bi, aj + j));
        }
        return;
    }
    let mid = before.len() / 2;
    let left = lcs_row(&before[..mid], after, base_map, false);
    let right = lcs_row(&before[mid..], after, base_map, true);
    let split = (0..=after.len())
        .max_by_key(|&j| left[j] + right[after.len() - j])
        .unwrap();
    drop(left);
    drop(right);
    matches(&before[..mid], &after[..split], base_map, bi, aj, out);
    matches(&before[mid..], &after[split..], base_map, bi + mid, aj + split, out);
}

/// Derive new-file line spans directly from a modified file's positioned hunks
/// when the file had no prior PR contribution to diff against.
pub(super) fn changed_spans_for_hunks(after: &[PositionedHunk]) -> Vec<ChangedLineSpan> {
    let mut spans: Vec<ChangedLineSpan> = lines(after, &[])
        .into_iter()
        .map(|line| ChangedLineSpan {
            start: line.new_line,
            end: line.new_line,
        })
        .collect();
    spans.sort_by_key(|s| (s.start, s.end));
    spans.dedup();
    spans
}

pub(super) fn changed_spans(
    before: &[PositionedHunk],
    after: &[PositionedHunk],
    matched_before: &[bool],
    matched_after: &[bool],
    unabsorbed: &[&PositionedHunk],
    base_map: &BaseLineMap,
) -> LineScopeResult {
    let before_lines = lines(before, matched_before);
    let after_lines = lines(after, matched_after);
    // Trim equal ends before computing LCS: large added files with a
    // small repair need space proportional to the repair, not the entire file.
    let mut start = 0;
    while start < before_lines.len().min(after_lines.len())
        && lines_match(&before_lines[start], &after_lines[start], base_map)
    {
        start += 1;
    }
    let (mut end_b, mut end_a) = (before_lines.len(), after_lines.len());
    while end_b > start && end_a > start && lines_match(&before_lines[end_b - 1], &after_lines[end_a - 1], base_map) {
        end_b -= 1;
        end_a -= 1;
    }
    let b = &before_lines[start..end_b];
    let a = &after_lines[start..end_a];
    let mut matched = Vec::new();
    matches(b, a, base_map, 0, 0, &mut matched);
    matched.push((b.len(), a.len()));
    let mut spans = Vec::new();
    let mut whole_file = false;
    let mut point = |line| spans.push(ChangedLineSpan { start: line, end: line });
    let (mut i, mut j) = (0, 0);
    for (next_b, next_a) in matched {
        for line in &a[j..next_a] {
            point(line.new_line);
        }
        for line in &b[i..next_b] {
            if unabsorbed.iter().any(|h| std::ptr::eq(*h, &before[line.hunk])) {
                if line.old_line == 0 {
                    let mapped = a
                        .get(j)
                        .filter(|al| al.old_line == 0)
                        .map_or_else(|| after_lines.last().map_or(1, |al| al.new_line + 1), |al| al.new_line);
                    point(mapped);
                } else if let Some(repaired_base_line) = base_map.project(line.old_line) {
                    // Within a replaced hunk use its repaired line; a dropped hunk
                    // maps through the base-branch delta and repaired PR edits to
                    // its deletion point in the repaired head.
                    let mapped = after_lines
                        .get(start + j)
                        .filter(|al| al.old_line == repaired_base_line)
                        .map_or_else(|| project_old_to_new(repaired_base_line, after), |al| al.new_line);
                    point(mapped);
                } else {
                    // Merge bases differ and current_main evidence is unavailable:
                    // fail closed so a dropped line cannot be mapped to an unrelated hunk.
                    whole_file = true;
                }
            }
        }
        i = next_b + 1;
        j = next_a + 1;
    }
    spans.sort_by_key(|s| (s.start, s.end));
    spans.dedup();
    LineScopeResult {
        changed_spans: spans,
        whole_file,
    }
}
