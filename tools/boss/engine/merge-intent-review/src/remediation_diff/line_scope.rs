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

fn hunk_old_range(hunk: &PositionedHunk) -> Option<(u64, u64, bool)> {
    let header = parse_hunk_header(hunk.raw.lines().next().unwrap_or_default())
        .ok()
        .flatten()?;
    let is_file_add = header.old_start == 0 && header.old_count == 0;
    let start = header.old_start;
    let end = header.old_start.saturating_add(header.old_count.saturating_sub(1));
    Some((start, end, is_file_add))
}

fn hunk_new_start(hunk: &PositionedHunk) -> u64 {
    parse_hunk_header(hunk.raw.lines().next().unwrap_or_default())
        .ok()
        .flatten()
        .map_or(1, |h| h.new_start.max(1))
}

fn hunk_context_lines(hunk: &PositionedHunk) -> Vec<&str> {
    hunk.raw
        .lines()
        .skip(1)
        .filter_map(|line| line.strip_prefix(' '))
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect()
}

fn hunks_correspond(bh: &PositionedHunk, ah: &PositionedHunk, base_map: &BaseLineMap) -> bool {
    let (Some((b_start, b_end, b_add)), Some((a_start, a_end, a_add))) = (hunk_old_range(bh), hunk_old_range(ah))
    else {
        return false;
    };
    if b_add && a_add {
        return true;
    }
    if b_add || a_add {
        return false;
    }
    match base_map {
        BaseLineMap::Identity | BaseLineMap::Hunks(_) => {
            let (Some(mapped_start), Some(mapped_end)) = (base_map.project(b_start), base_map.project(b_end)) else {
                return false;
            };
            mapped_start <= a_end && a_start <= mapped_end
        }
        BaseLineMap::Unavailable => {
            let b_ctx = hunk_context_lines(bh);
            let a_ctx = hunk_context_lines(ah);
            if b_ctx.is_empty() || a_ctx.is_empty() {
                return false;
            }
            if b_ctx == a_ctx {
                return true;
            }
            b_ctx
                .iter()
                .any(|line| line.len() >= 4 && line.chars().any(char::is_alphanumeric) && a_ctx.contains(line))
        }
    }
}

struct MatchCtx<'a> {
    before_hunks: &'a [PositionedHunk],
    after_hunks: &'a [PositionedHunk],
    base_map: &'a BaseLineMap,
}

impl MatchCtx<'_> {
    fn lines_match(&self, b: &Line<'_>, a: &Line<'_>) -> bool {
        b.text == a.text && hunks_correspond(&self.before_hunks[b.hunk], &self.after_hunks[a.hunk], self.base_map)
    }
}

// Hirschberg LCS keeps auxiliary memory linear even when repairs touch
// widely separated lines in a large PR-added file.
fn lcs_row(before: &[Line<'_>], after: &[Line<'_>], ctx: &MatchCtx<'_>, reverse: bool) -> Vec<usize> {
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
            row[j + 1] = if ctx.lines_match(&before[bi], &after[aj]) {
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
    ctx: &MatchCtx<'_>,
    bi: usize,
    aj: usize,
    out: &mut Vec<(usize, usize)>,
) {
    if before.is_empty() || after.is_empty() {
        return;
    }
    if before.len() == 1 {
        if let Some(j) = after.iter().position(|line| ctx.lines_match(&before[0], line)) {
            out.push((bi, aj + j));
        }
        return;
    }
    let mid = before.len() / 2;
    let left = lcs_row(&before[..mid], after, ctx, false);
    let right = lcs_row(&before[mid..], after, ctx, true);
    let split = (0..=after.len())
        .max_by_key(|&j| left[j] + right[after.len() - j])
        .unwrap();
    drop(left);
    drop(right);
    matches(&before[..mid], &after[..split], ctx, bi, aj, out);
    matches(&before[mid..], &after[split..], ctx, bi + mid, aj + split, out);
}

pub(super) fn changed_spans(
    before: &[PositionedHunk],
    after: &[PositionedHunk],
    matched_before: &[bool],
    matched_after: &[bool],
    unabsorbed: &[&PositionedHunk],
    base_map: &BaseLineMap,
) -> LineScopeResult {
    let ctx = MatchCtx {
        before_hunks: before,
        after_hunks: after,
        base_map,
    };
    let before_lines = lines(before, matched_before);
    let after_lines = lines(after, matched_after);
    // Trim equal ends before computing LCS: large added files with a
    // small repair need space proportional to the repair, not the entire file.
    let mut start = 0;
    while start < before_lines.len().min(after_lines.len())
        && ctx.lines_match(&before_lines[start], &after_lines[start])
    {
        start += 1;
    }
    let (mut end_b, mut end_a) = (before_lines.len(), after_lines.len());
    while end_b > start && end_a > start && ctx.lines_match(&before_lines[end_b - 1], &after_lines[end_a - 1]) {
        end_b -= 1;
        end_a -= 1;
    }
    let b = &before_lines[start..end_b];
    let a = &after_lines[start..end_a];
    let mut matched = Vec::new();
    matches(b, a, &ctx, 0, 0, &mut matched);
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
                    // locate via a corresponding unmatched repaired hunk's enclosing
                    // context if possible, otherwise fail closed to whole_file.
                    let matching_after: Vec<usize> = after
                        .iter()
                        .enumerate()
                        .filter(|(idx, ah)| {
                            !matched_after.get(*idx).copied().unwrap_or(false)
                                && hunks_correspond(&before[line.hunk], ah, base_map)
                        })
                        .map(|(idx, _)| idx)
                        .collect();
                    if let [after_idx] = matching_after.as_slice() {
                        let mapped = a[j..next_a]
                            .iter()
                            .find(|al| al.hunk == *after_idx)
                            .map_or_else(|| hunk_new_start(&after[*after_idx]), |al| al.new_line);
                        point(mapped);
                    } else {
                        whole_file = true;
                    }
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
