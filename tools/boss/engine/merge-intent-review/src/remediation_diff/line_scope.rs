//! Compare authored lines, rather than treating an unmatched PR hunk as changed in full.
use super::{ChangedLineSpan, PositionedHunk};
use boss_engine_unified_patch::parse_hunk_header;

struct Line<'a> {
    text: &'a str,
    new_line: u64,
    old_line: u64,
    hunk: usize,
}

fn lines(hunks: &[PositionedHunk]) -> Vec<Line<'_>> {
    let mut out = Vec::new();
    for (hunk, patch) in hunks.iter().enumerate() {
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

fn deletion_point(old_line: u64, after: &[PositionedHunk]) -> u64 {
    let mut offset = 0i128;
    for hunk in after {
        let header = parse_hunk_header(hunk.raw.lines().next().unwrap_or_default())
            .ok()
            .flatten()
            .unwrap();
        if old_line < header.old_start {
            break;
        }
        let (mut old, mut new) = (header.old_start, header.new_start.max(1));
        for line in hunk.raw.lines().skip(1) {
            if old >= old_line {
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

// Hirschberg LCS keeps auxiliary memory linear even when repairs touch
// widely separated lines in a large PR-added file.
fn lcs_row(before: &[Line<'_>], after: &[Line<'_>], reverse: bool) -> Vec<usize> {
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
            row[j + 1] = if before[bi].text == after[aj].text {
                diagonal + 1
            } else {
                row[j + 1].max(row[j])
            };
            diagonal = prior;
        }
    }
    row
}

fn matches(before: &[Line<'_>], after: &[Line<'_>], bi: usize, aj: usize, out: &mut Vec<(usize, usize)>) {
    if before.is_empty() || after.is_empty() {
        return;
    }
    if before.len() == 1 {
        if let Some(j) = after.iter().position(|line| line.text == before[0].text) {
            out.push((bi, aj + j));
        }
        return;
    }
    let mid = before.len() / 2;
    let left = lcs_row(&before[..mid], after, false);
    let right = lcs_row(&before[mid..], after, true);
    let split = (0..=after.len())
        .max_by_key(|&j| left[j] + right[after.len() - j])
        .unwrap();
    drop(left);
    drop(right);
    matches(&before[..mid], &after[..split], bi, aj, out);
    matches(&before[mid..], &after[split..], bi + mid, aj + split, out);
}

pub(super) fn changed_spans(
    before: &[PositionedHunk],
    after: &[PositionedHunk],
    unabsorbed: &[&PositionedHunk],
) -> Vec<ChangedLineSpan> {
    let before_lines = lines(before);
    let after_lines = lines(after);
    // Trim equal ends before computing LCS: large added files with a
    // small repair need space proportional to the repair, not the entire file.
    let mut start = 0;
    while start < before_lines.len().min(after_lines.len()) && before_lines[start].text == after_lines[start].text {
        start += 1;
    }
    let (mut end_b, mut end_a) = (before_lines.len(), after_lines.len());
    while end_b > start && end_a > start && before_lines[end_b - 1].text == after_lines[end_a - 1].text {
        end_b -= 1;
        end_a -= 1;
    }
    let b = &before_lines[start..end_b];
    let a = &after_lines[start..end_a];
    let mut matched = Vec::new();
    matches(b, a, 0, 0, &mut matched);
    matched.push((b.len(), a.len()));
    let mut spans = Vec::new();
    let mut point = |line| spans.push(ChangedLineSpan { start: line, end: line });
    let (mut i, mut j) = (0, 0);
    for (next_b, next_a) in matched {
        for line in &a[j..next_a] {
            point(line.new_line);
        }
        for line in &b[i..next_b] {
            if unabsorbed.iter().any(|h| std::ptr::eq(*h, &before[line.hunk])) {
                // Within a replaced hunk use its repaired line; a dropped hunk
                // maps through the repaired PR edits to its deletion point.
                let mapped = after_lines
                    .get(start + j)
                    .filter(|a| a.old_line == line.old_line)
                    .map_or_else(
                        || {
                            if line.old_line == 0 {
                                after_lines.last().map_or(1, |a| a.new_line + 1)
                            } else {
                                deletion_point(line.old_line, after)
                            }
                        },
                        |a| a.new_line,
                    );
                point(mapped);
            }
        }
        i = next_b + 1;
        j = next_a + 1;
    }
    spans.sort_by_key(|s| (s.start, s.end));
    spans.dedup();
    spans
}
