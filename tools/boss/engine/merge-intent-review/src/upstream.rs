//! Conservative evidence that main absorbed omitted hunks and preserved surviving targets.

use crate::source::RangeDiff;
use crate::{AuthoredFile, reviewable_authored_files};

#[derive(PartialEq, Eq)]
struct Edit<'a> {
    start: u64,
    removed: Vec<&'a str>,
    added: Vec<&'a str>,
}

struct Hunk<'a> {
    start: u64,
    old_lines: Vec<&'a str>,
    edits: Vec<Edit<'a>>,
    authored: Vec<&'a str>,
}

fn hunks(patch: &str) -> Option<Vec<Hunk<'_>>> {
    let mut hunks: Vec<Hunk<'_>> = Vec::new();
    let mut position = 0;
    let mut in_edit = false;
    for line in patch.split_terminator('\n') {
        if let Some(header) =
            boss_engine_unified_patch::parse_hunk_header(line.strip_suffix('\r').unwrap_or(line)).ok()?
        {
            position = header.old_start;
            hunks.push(Hunk {
                start: position,
                old_lines: vec![],
                edits: vec![],
                authored: vec![],
            });
            in_edit = false;
            continue;
        }
        let hunk = hunks.last_mut()?;
        let (prefix, text) = line.split_at_checked(1)?;
        match prefix {
            " " => {
                hunk.old_lines.push(text);
                position += 1;
                in_edit = false;
            }
            "+" | "-" => {
                if !in_edit {
                    hunk.edits.push(Edit {
                        start: position,
                        removed: vec![],
                        added: vec![],
                    });
                    in_edit = true;
                }
                let edit = hunk.edits.last_mut()?;
                hunk.authored.push(line);
                if prefix == "-" {
                    edit.removed.push(text);
                    hunk.old_lines.push(text);
                    position += 1;
                } else {
                    edit.added.push(text);
                }
            }
            // Leave newline markers and unsupported evidence to semantic review.
            _ => return None,
        }
    }
    (!hunks.is_empty()).then_some(hunks)
}

fn absorbed(hunk: &Hunk<'_>, main: &[Hunk<'_>]) -> bool {
    hunk.edits
        .iter()
        .all(|edit| main.iter().flat_map(|h| &h.edits).any(|other| other == edit))
}

// Only map unchanged ranges. Overlap (including context) needs semantic review;
// matching authored text alone cannot identify the intended call site.
fn survives(original: &Hunk<'_>, repaired: &Hunk<'_>, main: &[Hunk<'_>]) -> bool {
    let mut shift = 0i128;
    let end = original.start + original.old_lines.len() as u64;
    for edit in main.iter().flat_map(|h| &h.edits) {
        let edit_end = edit.start + edit.removed.len() as u64;
        if edit_end < original.start {
            shift += edit.added.len() as i128 - edit.removed.len() as i128;
        } else if edit.start <= end {
            return false;
        }
    }
    repaired.start as i128 == original.start as i128 + shift
        && repaired.old_lines == original.old_lines
        && repaired.authored == original.authored
        && repaired.edits.len() == original.edits.len()
        && original.edits.iter().zip(&repaired.edits).all(|(old, new)| {
            new.start as i128 == old.start as i128 + shift && old.removed == new.removed && old.added == new.added
        })
}

pub(super) fn file_dropped_changes_accounted_by_main(
    comparison: &RangeDiff,
    old: &AuthoredFile,
    new: Option<&AuthoredFile>,
) -> bool {
    let Some(main) = &comparison.current_main else {
        return false;
    };
    if main.merge_base != comparison.before.merge_base || main.head != comparison.after.merge_base {
        return false;
    }
    if new == Some(old) {
        return true;
    }
    if old.status != "modified"
        || old.previous_path.is_some()
        || new.is_some_and(|file| file.status != "modified" || file.previous_path.is_some())
    {
        return false;
    }
    let Some(upstream) = main.files.iter().find(|file| file.path == old.path) else {
        return false;
    };
    if !matches!(upstream.status.as_str(), "modified" | "removed")
        || upstream.previous_path.is_some()
        || upstream.evidence.blob_sha.is_some()
    {
        return false;
    }
    let original = comparison
        .before
        .positioned_patches
        .get(&old.path)
        .and_then(|patch| hunks(patch));
    let upstream = main.positioned_patches.get(&old.path).and_then(|patch| hunks(patch));
    let (Some(original), Some(upstream)) = (original, upstream) else {
        return false;
    };
    let remaining: Vec<_> = original.iter().filter(|hunk| !absorbed(hunk, &upstream)).collect();
    match new {
        Some(new) => {
            let repaired = comparison
                .after
                .positioned_patches
                .get(&new.path)
                .and_then(|patch| hunks(patch));
            repaired.is_some_and(|repaired| {
                !remaining.is_empty()
                    && remaining.len() == repaired.len()
                    && remaining
                        .iter()
                        .zip(&repaired)
                        .all(|(old, new)| survives(old, new, &upstream))
            })
        }
        None => remaining.is_empty(),
    }
}

pub(super) fn hunk_absorbed_by_main(comparison: &RangeDiff, old_path: &str, raw_hunk: &str) -> bool {
    let Some(main) = &comparison.current_main else {
        return false;
    };
    if main.merge_base != comparison.before.merge_base || main.head != comparison.after.merge_base {
        return false;
    }
    let Some(upstream_file) = main.files.iter().find(|file| file.path == old_path) else {
        return false;
    };
    if !matches!(upstream_file.status.as_str(), "modified" | "removed")
        || upstream_file.previous_path.is_some()
        || upstream_file.evidence.blob_sha.is_some()
    {
        return false;
    }
    let Some(upstream_hunks) = main.positioned_patches.get(old_path).and_then(|patch| hunks(patch)) else {
        return false;
    };
    let Some(parsed) = hunks(raw_hunk) else {
        return false;
    };
    parsed.iter().all(|hunk| absorbed(hunk, &upstream_hunks))
}

pub(super) fn accounts_for_dropped_changes(comparison: &RangeDiff) -> bool {
    let Some(main) = &comparison.current_main else {
        return false;
    };
    if main.merge_base != comparison.before.merge_base || main.head != comparison.after.merge_base {
        // Main's latest changes are not necessarily incorporated in this repair.
        return false;
    }
    let before = reviewable_authored_files(&comparison.before.files);
    let after = reviewable_authored_files(&comparison.after.files);
    if after.iter().any(|file| !before.iter().any(|old| old.path == file.path)) {
        return false;
    }
    before.iter().all(|old| {
        let new = after.iter().find(|file| file.path == old.path);
        file_dropped_changes_accounted_by_main(comparison, old, new)
    })
}

/// Preserve base coordinates in the three-way model evidence without changing
/// the legacy normalized comparison or doubling the serialized patch size.
pub(super) fn serialize(comparison: &RangeDiff) -> Result<String, serde_json::Error> {
    let mut value = serde_json::to_value(comparison)?;
    for (key, diff) in [
        ("original_pr_change", Some(&comparison.before)),
        ("conflict_fix_result", Some(&comparison.after)),
        ("current_main", comparison.current_main.as_ref()),
    ] {
        if let Some(diff) = diff {
            for (index, file) in diff.files.iter().enumerate() {
                if let Some(patch) = diff.positioned_patches.get(&file.path) {
                    value[key]["files"][index]["patch"] = serde_json::Value::String(patch.clone());
                }
            }
        }
    }
    serde_json::to_string(&value)
}

#[cfg(test)]
mod tests;
