//! Parse `Accept: application/vnd.github.diff` multi-file unified diffs so
//! ordinary large text files whose `files[].patch` was omitted from GitHub's
//! JSON compare payload still receive validated complete patches.

use std::collections::BTreeMap;

use boss_engine_unified_patch::parse_hunk_header;

use crate::source::SourceError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedFileDiff {
    pub identity: ParsedFileIdentity,
    pub patch: Option<String>,
    pub mode_changed: bool,
    pub is_binary: bool,
    pub similarity: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedFileIdentity {
    pub blob_sha: Option<String>,
    pub previous_path: Option<String>,
    pub status: &'static str,
}

fn invalid_diff() -> SourceError {
    SourceError::Incomplete("invalid or truncated unified diff response".into())
}

fn unquote_c_path(quoted: &str) -> Result<String, SourceError> {
    let inner = quoted
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .ok_or_else(invalid_diff)?;
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        let byte = bytes[idx];
        if byte != b'\\' {
            out.push(byte);
            idx += 1;
            continue;
        }
        idx += 1;
        let escaped = *bytes.get(idx).ok_or_else(invalid_diff)?;
        match escaped {
            b'\\' => {
                out.push(b'\\');
                idx += 1;
            }
            b'"' => {
                out.push(b'"');
                idx += 1;
            }
            b'a' => {
                out.push(0x07);
                idx += 1;
            }
            b'b' => {
                out.push(0x08);
                idx += 1;
            }
            b'f' => {
                out.push(0x0c);
                idx += 1;
            }
            b'n' => {
                out.push(b'\n');
                idx += 1;
            }
            b'r' => {
                out.push(b'\r');
                idx += 1;
            }
            b't' => {
                out.push(b'\t');
                idx += 1;
            }
            b'v' => {
                out.push(0x0b);
                idx += 1;
            }
            b'0'..=b'7' => {
                let mut value = 0u32;
                let mut count = 0;
                while count < 3 && idx < bytes.len() && matches!(bytes[idx], b'0'..=b'7') {
                    value = (value * 8) + u32::from(bytes[idx] - b'0');
                    idx += 1;
                    count += 1;
                }
                let oct = u8::try_from(value).map_err(|_| invalid_diff())?;
                out.push(oct);
            }
            _ => return Err(invalid_diff()),
        }
    }
    String::from_utf8(out).map_err(|_| invalid_diff())
}

fn parse_header_path(raw: &str, side_prefix: &str) -> Result<Option<String>, SourceError> {
    let raw = raw.split('\t').next().unwrap_or(raw);
    if raw == "/dev/null" {
        return Ok(None);
    }
    let decoded = if raw.starts_with('"') {
        unquote_c_path(raw)?
    } else {
        raw.to_owned()
    };
    let path = decoded.strip_prefix(side_prefix).ok_or_else(invalid_diff)?;
    if path.is_empty() {
        return Err(invalid_diff());
    }
    Ok(Some(path.to_owned()))
}

#[derive(Default)]
struct EntryMeta {
    mode_changed: bool,
    is_binary: bool,
    similarity: Option<u8>,
    blob_sha: Option<String>,
}

#[derive(Default)]
struct EntryHeader {
    old_path: Option<String>,
    new_path: Option<String>,
    rename_to: Option<String>,
    copied: bool,
    meta: EntryMeta,
}

#[derive(Default)]
struct HunkState {
    lines: Vec<String>,
    started: bool,
    remaining: (u64, u64),
    can_mark_no_newline: bool,
}

#[derive(Default)]
struct ActiveEntry {
    header: EntryHeader,
    hunks: HunkState,
}

impl ActiveEntry {
    fn new() -> Self {
        Self::default()
    }

    fn finish(self, out: &mut BTreeMap<String, ParsedFileDiff>) -> Result<(), SourceError> {
        if self.hunks.remaining != (0, 0) {
            return Err(invalid_diff());
        }
        let status = match (&self.header.old_path, &self.header.new_path) {
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            (Some(old), Some(new)) if old != new => {
                if self.header.copied {
                    "copied"
                } else {
                    "renamed"
                }
            }
            _ => "modified",
        };
        let previous_path = matches!(status, "renamed" | "copied")
            .then(|| self.header.old_path.clone())
            .flatten();
        let Some(filename) = self.header.new_path.or(self.header.rename_to).or(self.header.old_path) else {
            // Mode-only or binary entry whose header did not carry `---`/`+++`
            // or `diff --git` paths: callers looking up that file by inventory
            // filename will see `None` and fail closed.
            return Ok(());
        };
        let patch = (!self.hunks.lines.is_empty()).then(|| self.hunks.lines.join("\n"));
        if out
            .insert(
                filename,
                ParsedFileDiff {
                    identity: ParsedFileIdentity {
                        previous_path,
                        status,
                        blob_sha: self.header.meta.blob_sha,
                    },
                    patch,
                    mode_changed: self.header.meta.mode_changed,
                    is_binary: self.header.meta.is_binary,
                    similarity: self.header.meta.similarity,
                },
            )
            .is_some()
        {
            return Err(invalid_diff());
        }
        Ok(())
    }
}

pub(super) fn parse_unified_diff(diff: &str) -> Result<BTreeMap<String, ParsedFileDiff>, SourceError> {
    let mut entries = BTreeMap::new();
    let mut current: Option<ActiveEntry> = None;

    for raw_line in diff.split_inclusive('\n') {
        let line = raw_line.strip_suffix('\n').unwrap_or(raw_line);
        let structural = line.strip_suffix('\r').unwrap_or(line);

        let at_hunk_boundary = current.as_ref().is_none_or(|entry| entry.hunks.remaining == (0, 0));
        if at_hunk_boundary && structural.starts_with("diff --git ") {
            if let Some(prev) = current.take() {
                prev.finish(&mut entries)?;
            }
            let mut entry = ActiveEntry::new();
            let (git_old_path, git_new_path) = parse_diff_git_paths(structural)?;
            entry.header.old_path = git_old_path;
            entry.header.new_path = git_new_path;
            current = Some(entry);
            continue;
        }

        let entry = current.as_mut().ok_or_else(invalid_diff)?;
        if entry.hunks.remaining == (0, 0) {
            if let Some(hunk) = parse_hunk_header(structural).map_err(|_| invalid_diff())? {
                entry.hunks.started = true;
                entry.hunks.remaining = (hunk.old_count, hunk.new_count);
                entry.hunks.can_mark_no_newline = false;
                entry.hunks.lines.push(line.to_owned());
                continue;
            }
            if structural == r"\ No newline at end of file" && entry.hunks.can_mark_no_newline {
                entry.hunks.lines.push(line.to_owned());
                entry.hunks.can_mark_no_newline = false;
                continue;
            }
            if entry.hunks.started {
                return Err(invalid_diff());
            }
            if structural.starts_with("new file mode ") {
                entry.header.old_path = None;
            } else if structural.starts_with("deleted file mode ") {
                entry.header.new_path = None;
            }
            if is_mode_or_type_header(structural) {
                entry.header.meta.mode_changed = true;
            } else if let Some(index) = structural.strip_prefix("index ") {
                entry.header.meta.blob_sha = index.split_once("..").and_then(|(before, after)| {
                    let sha = after.split_whitespace().next()?;
                    let sha = if sha.bytes().all(|byte| byte == b'0') {
                        before
                    } else {
                        sha
                    };
                    (sha.len() == 40 && sha.bytes().all(|byte| byte.is_ascii_hexdigit())).then(|| sha.to_owned())
                });
            } else if structural.starts_with("Binary files ") || structural == "GIT binary patch" {
                entry.header.meta.is_binary = true;
            } else if let Some(rest) = structural.strip_prefix("similarity index ") {
                if let Some(pct) = rest.strip_suffix('%').and_then(|s| s.parse::<u8>().ok()) {
                    entry.header.meta.similarity = Some(pct);
                }
            } else if let Some(rest) = structural
                .strip_prefix("rename from ")
                .or_else(|| structural.strip_prefix("copy from "))
            {
                entry.header.copied = structural.starts_with("copy from ");
                let decoded = if rest.starts_with('"') {
                    unquote_c_path(rest)?
                } else {
                    rest.to_owned()
                };
                entry.header.old_path = Some(decoded);
            } else if let Some(rest) = structural
                .strip_prefix("rename to ")
                .or_else(|| structural.strip_prefix("copy to "))
            {
                entry.header.copied = structural.starts_with("copy to ");
                let decoded = if rest.starts_with('"') {
                    unquote_c_path(rest)?
                } else {
                    rest.to_owned()
                };
                entry.header.new_path = Some(decoded.clone());
                entry.header.rename_to = Some(decoded);
            } else if let Some(rest) = structural.strip_prefix("--- ") {
                entry.header.old_path = parse_header_path(rest, "a/")?;
            } else if let Some(rest) = structural.strip_prefix("+++ ") {
                entry.header.new_path = parse_header_path(rest, "b/")?;
            }
            continue;
        }

        if structural == r"\ No newline at end of file" && entry.hunks.can_mark_no_newline {
            entry.hunks.lines.push(line.to_owned());
            entry.hunks.can_mark_no_newline = false;
            continue;
        }
        let (consume_old, consume_new) = match line.as_bytes().first() {
            Some(b' ') => (1, 1),
            Some(b'-') => (1, 0),
            Some(b'+') => (0, 1),
            _ => return Err(invalid_diff()),
        };
        entry.hunks.remaining.0 = entry
            .hunks
            .remaining
            .0
            .checked_sub(consume_old)
            .ok_or_else(invalid_diff)?;
        entry.hunks.remaining.1 = entry
            .hunks
            .remaining
            .1
            .checked_sub(consume_new)
            .ok_or_else(invalid_diff)?;
        entry.hunks.can_mark_no_newline = true;
        entry.hunks.lines.push(line.to_owned());
    }

    if let Some(last) = current {
        last.finish(&mut entries)?;
    }
    Ok(entries)
}

/// Git always emits `new file mode` / `deleted file mode` for added and
/// removed files. Regular-file modes (blob 100644 or executable 100755) are
/// the inventory's ordinary add/delete, not a mode or object-type change.
/// Anything else (symlink 120000, gitlink 160000, …) is a type change.
/// `old mode` / `new mode` always mean an existing file's mode flipped.
fn is_regular_git_file_mode(mode: &str) -> bool {
    matches!(mode.trim(), "100644" | "100755")
}

fn is_mode_or_type_header(line: &str) -> bool {
    if line.starts_with("old mode ") || line.starts_with("new mode ") {
        return true;
    }
    if let Some(mode) = line
        .strip_prefix("deleted file mode ")
        .or_else(|| line.strip_prefix("new file mode "))
    {
        return !is_regular_git_file_mode(mode);
    }
    false
}

fn parse_diff_git_paths(line: &str) -> Result<(Option<String>, Option<String>), SourceError> {
    let rest = line.strip_prefix("diff --git ").ok_or_else(invalid_diff)?;
    let Some((old_raw, new_raw)) = split_git_path_pair(rest)? else {
        return Ok((None, None));
    };
    Ok((git_path_to_repo_path(&old_raw)?, git_path_to_repo_path(&new_raw)?))
}

fn git_path_to_repo_path(raw: &str) -> Result<Option<String>, SourceError> {
    if raw == "/dev/null" {
        return Ok(None);
    }
    let decoded = if raw.starts_with('"') {
        unquote_c_path(raw)?
    } else {
        raw.to_owned()
    };
    let path = decoded
        .strip_prefix("a/")
        .or_else(|| decoded.strip_prefix("b/"))
        .ok_or_else(invalid_diff)?;
    if path.is_empty() {
        return Err(invalid_diff());
    }
    Ok(Some(path.to_owned()))
}

fn split_git_path_pair(rest: &str) -> Result<Option<(String, String)>, SourceError> {
    if rest.is_empty() {
        return Err(invalid_diff());
    }
    if rest.starts_with('"') {
        let mut idx = 0;
        let first = take_quoted_git_path_token(rest, &mut idx)?;
        if rest.get(idx..idx + 1) != Some(" ") {
            return Err(invalid_diff());
        }
        let second = &rest[idx + 1..];
        if second.is_empty() {
            return Err(invalid_diff());
        }
        if second.starts_with('"') {
            let mut second_idx = 0;
            let parsed = take_quoted_git_path_token(second, &mut second_idx)?;
            if second_idx != second.len() {
                return Err(invalid_diff());
            }
            return Ok(Some((first, parsed)));
        }
        return Ok(Some((first, second.to_owned())));
    }
    if rest.ends_with('"')
        && let Some(pos) = rest.find(" \"")
    {
        let first = &rest[..pos];
        let second = &rest[pos + 1..];
        let mut second_idx = 0;
        let parsed = take_quoted_git_path_token(second, &mut second_idx)?;
        if !first.is_empty() && second_idx == second.len() {
            return Ok(Some((first.to_owned(), parsed)));
        }
    }
    // Identical unquoted paths `a/<p> b/<p>` (including paths containing spaces
    // or even `" b/"`).
    if rest.len() % 2 == 1 {
        let mid = rest.len() / 2;
        if rest.as_bytes()[mid] == b' ' {
            let first = &rest[..mid];
            let second = &rest[mid + 1..];
            if let (Some(a), Some(b)) = (first.strip_prefix("a/"), second.strip_prefix("b/"))
                && !a.is_empty()
                && a == b
            {
                return Ok(Some((first.to_owned(), second.to_owned())));
            }
        }
    }
    // Unquoted rename/copy `a/<old> b/<new>`: split at the unique `" b/"`
    // boundary when unambiguous, or defer to `rename from`/`rename to`/`---`/`+++`
    // if multiple `" b/"` substrings appear.
    let mut matches = rest.match_indices(" b/");
    if let Some((pos, _)) = matches.next() {
        if matches.next().is_none() {
            let first = &rest[..pos];
            let second = &rest[pos + 1..];
            if !first.is_empty() && !second.is_empty() {
                return Ok(Some((first.to_owned(), second.to_owned())));
            }
        } else if rest.starts_with("a/") {
            return Ok(None);
        }
    }
    // Fallback for `/dev/null` or non-standard two-token unquoted headers.
    let mut parts = rest.split(' ');
    let (Some(first), Some(second), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(invalid_diff());
    };
    if first.is_empty() || second.is_empty() {
        return Err(invalid_diff());
    }
    Ok(Some((first.to_owned(), second.to_owned())))
}

fn take_quoted_git_path_token(rest: &str, idx: &mut usize) -> Result<String, SourceError> {
    let bytes = rest.as_bytes();
    if *idx >= bytes.len() || bytes[*idx] != b'"' {
        return Err(invalid_diff());
    }
    let start = *idx;
    *idx += 1;
    while *idx < bytes.len() {
        if bytes[*idx] == b'\\' {
            *idx = idx.checked_add(2).ok_or_else(invalid_diff)?;
            continue;
        }
        if bytes[*idx] == b'"' {
            *idx += 1;
            return Ok(rest[start..*idx].to_owned());
        }
        *idx += 1;
    }
    Err(invalid_diff())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_and_deleted_regular_file_modes_are_not_mode_changes() {
        for header in [
            "new file mode 100644",
            "new file mode 100755",
            "deleted file mode 100644",
            "deleted file mode 100755",
        ] {
            assert!(!is_mode_or_type_header(header), "{header}");
        }
        for header in [
            "old mode 100644",
            "new mode 100755",
            "new file mode 120000",
            "deleted file mode 160000",
        ] {
            assert!(is_mode_or_type_header(header), "{header}");
        }
    }
}
