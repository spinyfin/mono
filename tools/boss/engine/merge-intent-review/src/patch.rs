//! Validate complete unified hunks before removing position-only differences.
use crate::source::SourceError;

fn invalid() -> SourceError {
    SourceError::Incomplete("invalid or truncated unified patch".into())
}

fn range(text: &str, prefix: char) -> Result<(u64, u64), SourceError> {
    let text = text.strip_prefix(prefix).ok_or_else(invalid)?;
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    let number = |value: &str| {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(invalid());
        }
        value.parse::<u64>().map_err(|_| invalid())
    };
    let start = number(start)?;
    let count = number(count)?;
    if start == 0 && count != 0 {
        return Err(invalid());
    }
    start.checked_add(count).ok_or_else(invalid)?;
    Ok((start, count))
}

pub(super) fn normalize(patch: &str, additions: u64, deletions: u64) -> Result<String, SourceError> {
    let mut remaining = None;
    let mut previous_ends = None;
    let mut added = 0;
    let mut deleted = 0;
    let mut can_mark_no_newline = false;
    let mut normalized = Vec::new();
    for line in patch.split_inclusive('\n') {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let structural_line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(header) = structural_line.strip_prefix("@@ ") {
            if remaining.is_some_and(|counts| counts != (0, 0)) {
                return Err(invalid());
            }
            let (ranges, heading) = header.split_once(" @@").ok_or_else(invalid)?;
            if !heading.is_empty() && !heading.starts_with(' ') {
                return Err(invalid());
            }
            let (old, new) = ranges.split_once(' ').ok_or_else(invalid)?;
            let (old_start, old_count) = range(old, '-')?;
            let (new_start, new_count) = range(new, '+')?;
            if old_count == 0 && new_count == 0 {
                return Err(invalid());
            }
            if previous_ends.is_some_and(|(old_end, new_end)| old_start < old_end || new_start < new_end) {
                return Err(invalid());
            }
            previous_ends = Some((old_start + old_count, new_start + new_count));
            remaining = Some((old_count, new_count));
            normalized.push(format!("@@{heading}"));
            can_mark_no_newline = false;
            continue;
        }
        if structural_line == r"\ No newline at end of file" && can_mark_no_newline {
            normalized.push(line.to_owned());
            can_mark_no_newline = false;
            continue;
        }
        let (old, new) = remaining.as_mut().ok_or_else(invalid)?;
        let (consume_old, consume_new) = match line.as_bytes().first() {
            Some(b' ') => (1, 1),
            Some(b'-') => {
                deleted += 1;
                (1, 0)
            }
            Some(b'+') => {
                added += 1;
                (0, 1)
            }
            _ => return Err(invalid()),
        };
        *old = old.checked_sub(consume_old).ok_or_else(invalid)?;
        *new = new.checked_sub(consume_new).ok_or_else(invalid)?;
        can_mark_no_newline = true;
        normalized.push(line.to_owned());
    }
    if remaining != Some((0, 0)) || added != additions || deleted != deletions {
        return Err(invalid());
    }
    Ok(normalized.join("\n"))
}

/// Generated lockfiles CI already validates. Regeneration after a rebase is
/// not itself a reason to ask for another review of the PR.
pub(super) fn is_generated_lockfile(path: &str) -> bool {
    matches!(
        path.rsplit('/').next().unwrap_or(path),
        "Cargo.lock" | "MODULE.bazel.lock"
    )
}

/// Added and removed lines only: hunk offsets, headings, and context are
/// rebase noise. A `\ No newline at end of file` marker stays attached to
/// the authored line it follows.
pub(super) fn authored_lines(patch: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut keep_no_newline = false;
    for line in patch.split('\n') {
        if line.starts_with("@@") {
            keep_no_newline = false;
            continue;
        }
        if line == r"\ No newline at end of file" {
            if keep_no_newline {
                lines.push(line);
            }
            keep_no_newline = false;
            continue;
        }
        let authored = matches!(line.as_bytes().first(), Some(b'+' | b'-'));
        if authored {
            lines.push(line);
        }
        keep_no_newline = authored;
    }
    lines
}
