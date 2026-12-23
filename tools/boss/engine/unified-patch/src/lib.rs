//! Validate complete unified diff hunks and strip position-only line numbers.

use std::fmt;

mod location;
pub use location::parse_location_line_ranges;

/// Returned when a unified patch is malformed, truncated, has overlapping or
/// out-of-order hunks, or disagrees with the caller's expected line counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPatchError;

impl fmt::Display for InvalidPatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid or truncated unified patch")
    }
}

impl std::error::Error for InvalidPatchError {}

/// Expected total added (`+`) and removed (`-`) lines across all hunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedCounts {
    pub additions: u64,
    pub deletions: u64,
}

/// Parsed `@@ -old +new @@ heading` line. `heading` includes the leading space
/// when one is present, matching the original header suffix after ` @@`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HunkHeader<'a> {
    pub old_start: u64,
    pub old_count: u64,
    pub new_start: u64,
    pub new_count: u64,
    pub heading: &'a str,
}

fn parse_range(text: &str, prefix: char) -> Result<(u64, u64), InvalidPatchError> {
    let text = text.strip_prefix(prefix).ok_or(InvalidPatchError)?;
    let (start, count) = text.split_once(',').unwrap_or((text, "1"));
    let number = |value: &str| {
        if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(InvalidPatchError);
        }
        value.parse::<u64>().map_err(|_| InvalidPatchError)
    };
    let start = number(start)?;
    let count = number(count)?;
    if start == 0 && count != 0 {
        return Err(InvalidPatchError);
    }
    start.checked_add(count).ok_or(InvalidPatchError)?;
    Ok((start, count))
}

/// Parse a unified-diff hunk header. Returns `Ok(None)` when `structural_line`
/// is not a hunk header. Rejects malformed ranges, missing ` @@`, headings
/// without a leading space, and empty `0,0` hunks.
pub fn parse_hunk_header(structural_line: &str) -> Result<Option<HunkHeader<'_>>, InvalidPatchError> {
    let Some(header) = structural_line.strip_prefix("@@ ") else {
        return Ok(None);
    };
    let (ranges, heading) = header.split_once(" @@").ok_or(InvalidPatchError)?;
    if !heading.is_empty() && !heading.starts_with(' ') {
        return Err(InvalidPatchError);
    }
    let (old, new) = ranges.split_once(' ').ok_or(InvalidPatchError)?;
    let (old_start, old_count) = parse_range(old, '-')?;
    let (new_start, new_count) = parse_range(new, '+')?;
    if old_count == 0 && new_count == 0 {
        return Err(InvalidPatchError);
    }
    Ok(Some(HunkHeader {
        old_start,
        old_count,
        new_start,
        new_count,
        heading,
    }))
}

/// Validate complete unified hunks and remove position-only line ranges from
/// hunk headers.
///
/// Content carriage returns (`\r`) are preserved so CRLF-only edits remain
/// distinct from LF lines. When `expected_counts` is `Some`, total `+` and `-`
/// lines across all hunks must also match; passing `None` omits that check
/// without weakening complete-hunk validation.
pub fn normalize(patch: &str, expected_counts: Option<ExpectedCounts>) -> Result<String, InvalidPatchError> {
    let mut remaining = None;
    let mut previous_ends = None;
    let mut added = 0u64;
    let mut deleted = 0u64;
    let mut can_mark_no_newline = false;
    let mut normalized = Vec::new();
    for line in patch.split_inclusive('\n') {
        let line = line.strip_suffix('\n').unwrap_or(line);
        let structural_line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(hunk) = parse_hunk_header(structural_line)? {
            if remaining.is_some_and(|counts| counts != (0, 0)) {
                return Err(InvalidPatchError);
            }
            if previous_ends.is_some_and(|(old_end, new_end)| hunk.old_start < old_end || hunk.new_start < new_end) {
                return Err(InvalidPatchError);
            }
            previous_ends = Some((hunk.old_start + hunk.old_count, hunk.new_start + hunk.new_count));
            remaining = Some((hunk.old_count, hunk.new_count));
            normalized.push(format!("@@{}", hunk.heading));
            can_mark_no_newline = false;
            continue;
        }
        if structural_line == r"\ No newline at end of file" && can_mark_no_newline {
            normalized.push(line.to_owned());
            can_mark_no_newline = false;
            continue;
        }
        let (old, new) = remaining.as_mut().ok_or(InvalidPatchError)?;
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
            _ => return Err(InvalidPatchError),
        };
        *old = old.checked_sub(consume_old).ok_or(InvalidPatchError)?;
        *new = new.checked_sub(consume_new).ok_or(InvalidPatchError)?;
        can_mark_no_newline = true;
        normalized.push(line.to_owned());
    }
    if remaining != Some((0, 0)) {
        return Err(InvalidPatchError);
    }
    if let Some(expected) = expected_counts
        && (added != expected.additions || deleted != expected.deletions)
    {
        return Err(InvalidPatchError);
    }
    Ok(normalized.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(additions: u64, deletions: u64) -> Option<ExpectedCounts> {
        Some(ExpectedCounts { additions, deletions })
    }

    #[test]
    fn normalizes_hunk_positions_and_preserves_boundaries_and_headings() {
        let patch = "@@ -1 +1 @@ fn first\n-old\n+new\n@@ -10 +20 @@\n-before\n+after";
        let normalized = normalize(patch, counts(2, 2)).unwrap();
        assert_eq!(normalized, "@@ fn first\n-old\n+new\n@@\n-before\n+after");

        let moved = patch.replace("-1 +1", "-3 +4").replace("-10 +20", "-30 +40");
        assert_eq!(normalized, normalize(&moved, counts(2, 2)).unwrap());
        assert_eq!(normalized, normalize(&moved, None).unwrap());
    }

    #[test]
    fn supports_pure_insert_delete_and_no_newline_markers() {
        assert_eq!(
            normalize("@@ -0,0 +1,2 @@\n+one\n+two", counts(2, 0)).unwrap(),
            "@@\n+one\n+two"
        );
        assert_eq!(
            normalize("@@ -1,2 +0,0 @@\n-one\n-two", counts(0, 2)).unwrap(),
            "@@\n-one\n-two"
        );
        assert_eq!(
            normalize(
                "@@ -1,2 +1,2 @@\n context\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file",
                counts(1, 1),
            )
            .unwrap(),
            "@@\n context\n-old\n\\ No newline at end of file\n+new\n\\ No newline at end of file"
        );
    }

    #[test]
    fn rejects_truncated_and_malformed_hunks_with_or_without_expected_counts() {
        let invalid_patches = [
            "",
            "@@ -1,2 +1,2 @@\n-old\n+new",
            "-old\n+new",
            "@@ -x +1 @@\n-old\n+new",
            "@@ -1 +1 @@\n-old\n+new\n extra",
            "@@ -1 +1 @@\n-old\n+new\n@@ -8 +8 @@",
            "@@ -1,0 +1,0 @@",
            "@@ -0,1 +1,1 @@\n-old\n+new",
            "@@ -1 +1 @@heading-without-space\n-old\n+new",
            "@@ -1 +1 @@\n\\ No newline at end of file\n-old\n+new",
            "@@ -1 +1 @@\n-old\n\\ No newline at end of file\n\\ No newline at end of file\n+new",
            "@@ -18446744073709551615,1 +1,1 @@\n-old\n+new",
        ];
        for patch in invalid_patches {
            assert_eq!(normalize(patch, counts(1, 1)), Err(InvalidPatchError), "{patch:?}");
            assert_eq!(normalize(patch, None), Err(InvalidPatchError), "{patch:?}");
        }
    }

    #[test]
    fn rejects_overlapping_or_out_of_order_hunks() {
        let overlapping_old = "@@ -1,3 +1,3 @@\n a\n-b\n+c\n d\n@@ -3,1 +5,1 @@\n-x\n+y";
        let overlapping_new = "@@ -1,3 +1,3 @@\n a\n-b\n+c\n d\n@@ -5,1 +3,1 @@\n-x\n+y";
        for patch in [overlapping_old, overlapping_new] {
            assert_eq!(normalize(patch, counts(2, 2)), Err(InvalidPatchError), "{patch:?}");
            assert_eq!(normalize(patch, None), Err(InvalidPatchError), "{patch:?}");
        }

        // Adjacent non-overlapping hunks are valid (end is exclusive: 1 + 3 = 4 <= 4).
        let adjacent = "@@ -1,3 +1,3 @@\n a\n-b\n+c\n d\n@@ -4,1 +4,1 @@\n-x\n+y";
        assert!(normalize(adjacent, counts(2, 2)).is_ok());
        assert!(normalize(adjacent, None).is_ok());
    }

    #[test]
    fn validates_expected_counts_when_provided() {
        let patch = "@@ -1 +1 @@\n-old\n+new";
        assert!(normalize(patch, counts(1, 1)).is_ok());
        assert!(normalize(patch, None).is_ok());
        assert_eq!(normalize(patch, counts(2, 1)), Err(InvalidPatchError));
        assert_eq!(normalize(patch, counts(1, 2)), Err(InvalidPatchError));
        assert_eq!(normalize(patch, counts(0, 0)), Err(InvalidPatchError));
    }

    #[test]
    fn preserves_content_carriage_returns() {
        let lf = normalize("@@ -0,0 +1 @@\n+foo\n", counts(1, 0)).unwrap();
        let crlf = normalize("@@ -0,0 +1 @@\n+foo\r\n", counts(1, 0)).unwrap();
        assert_ne!(lf, crlf);
        assert_eq!(lf, "@@\n+foo");
        assert_eq!(crlf, "@@\n+foo\r");

        // CRLF on structural lines (hunk header and no-newline marker) is accepted.
        let crlf_structural = "@@ -1 +1 @@\r\n-old\r\n\\ No newline at end of file\r\n+new\r\n";
        assert!(normalize(crlf_structural, counts(1, 1)).is_ok());
        assert!(normalize(crlf_structural, None).is_ok());
    }

    #[test]
    fn error_display_describes_invalid_or_truncated_patch() {
        assert_eq!(InvalidPatchError.to_string(), "invalid or truncated unified patch");
    }
}
