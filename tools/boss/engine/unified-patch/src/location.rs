//! Line anchors in a review finding's free-text `location`.

/// Extract explicit 1-based `(start, end)` line ranges from a finding's
/// `location` string, ignoring digits embedded in identifiers such as
/// `parse_v2` or `Sha256`.
///
/// Accepted anchors are `L42`, `~42`, `:42`, `line 42` and `lines 42`, each
/// optionally preceded by `~`, and each optionally extended to a range with
/// `-`, `–`, `..` or `..=` (the end may repeat `~` or `L`).
pub fn parse_location_line_ranges(location: &str) -> Vec<(u64, u64)> {
    let bytes = location.as_bytes();
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(digits) = anchor_digits_at(bytes, i)
            && let Some((start, end, next)) = range_at(location, digits)
        {
            ranges.push((start, end));
            i = next;
            continue;
        }
        i += 1;
    }
    ranges
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Where the line number starts if an anchor begins at byte `i`.
fn anchor_digits_at(bytes: &[u8], i: usize) -> Option<usize> {
    let after_identifier = i > 0 && is_identifier_byte(bytes[i - 1]);
    let digits = match bytes[i] {
        b'~' => i + 1,
        // `::` is a Rust path separator, not an anchor.
        b':' if i == 0 || bytes[i - 1] != b':' => i + 1,
        b'L' | b'l' if !after_identifier => match keyword_len(&bytes[i..]) {
            Some(len) => {
                let mut at = i + len;
                while matches!(bytes.get(at), Some(b' ' | b'\t' | b'~')) {
                    at += 1;
                }
                skip_l(bytes, at)
            }
            None => i + 1,
        },
        _ => return None,
    };
    bytes.get(digits).is_some_and(u8::is_ascii_digit).then_some(digits)
}

fn keyword_len(bytes: &[u8]) -> Option<usize> {
    [b"lines".as_slice(), b"line".as_slice()]
        .into_iter()
        .find(|word| {
            bytes
                .get(..word.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(word))
        })
        .map(<[u8]>::len)
}

fn skip_l(bytes: &[u8], at: usize) -> usize {
    at + usize::from(matches!(bytes.get(at), Some(b'L' | b'l')))
}

/// A positive number starting at `at` that is not the prefix of an identifier
/// (`L42abc`), and the byte after it.
fn number_at(text: &str, at: usize) -> Option<(u64, usize)> {
    let bytes = text.as_bytes();
    let mut end = at;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if bytes.get(end).is_some_and(|byte| is_identifier_byte(*byte)) {
        return None;
    }
    let number: u64 = text.get(at..end)?.parse().ok()?;
    (number > 0).then_some((number, end))
}

fn range_at(text: &str, at: usize) -> Option<(u64, u64, usize)> {
    let (first, next) = number_at(text, at)?;
    let rest = &text[next..];
    // `..=` precedes `..` so the longer separator wins.
    let second = ["..=", "..", "-", "–"]
        .into_iter()
        .find(|separator| rest.starts_with(separator))
        .and_then(|separator| {
            let bytes = text.as_bytes();
            let mut at = next + separator.len();
            at += usize::from(bytes.get(at) == Some(&b'~'));
            number_at(text, skip_l(bytes, at))
        });
    Some(match second {
        Some((second, end)) => (first.min(second), first.max(second), end),
        None => (first, first, next),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_location_line_ranges;

    #[test]
    fn parses_reviewer_location_formats_without_matching_identifier_digits() {
        for (location, expected) in [
            ("fn foo, ~L42", vec![(42, 42)]),
            ("fn foo, ~42", vec![(42, 42)]),
            ("L10-L25", vec![(10, 25)]),
            ("L42..=L50", vec![(42, 50)]),
            ("L42..50", vec![(42, 50)]),
            ("lines 80–95", vec![(80, 95)]),
            ("lines ~42", vec![(42, 42)]),
            ("line42", vec![(42, 42)]),
            ("src/foo.rs:12-18", vec![(12, 18)]),
            ("L5 and :9", vec![(5, 5), (9, 9)]),
            ("—— fn café_lookup (line 2–3)", vec![(2, 3)]),
            ("fn handle_v2::Sha256", vec![]),
            ("L42abc", vec![]),
            ("L0", vec![]),
            ("日本語シンボル", vec![]),
        ] {
            assert_eq!(parse_location_line_ranges(location), expected, "{location}");
        }
    }
}
