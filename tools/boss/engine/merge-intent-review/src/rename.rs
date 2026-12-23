//! Pair approved and repaired PR files across git renames and copies.
//!
//! GitHub's compare inventory already runs rename detection (`status: renamed`
//! / `copied` plus `previous_filename`). Matching uses that (old path → new
//! path) identity, maps approved paths through main's own renames, and
//! coalesces a unique add+delete of the same contents into a rename when one
//! side's inventory did not. Ambiguous pairings fail closed with the file and
//! reason; they never count as preserved.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::source::{FilePatch, RangeDiff};
use crate::{AuthoredFile, AuthoredIdentity, reviewable_authored_files};

pub(super) fn contributions_match(comparison: &RangeDiff) -> Result<bool, String> {
    let before = reviewable_authored_files(&comparison.before.files);
    let after = reviewable_authored_files(&comparison.after.files);
    let map = applicable_main_renames(comparison);
    let same_base = comparison.before.merge_base == comparison.after.merge_base;
    let pairs = pair_files(&before, &after, &map)?;
    if pairs.iter().any(|pair| pair.before.is_none() || pair.after.is_none()) {
        return Ok(false);
    }
    for pair in &pairs {
        let before = pair.before.as_ref().expect("paired");
        let after = pair.after.as_ref().expect("paired");
        if !preserves_identity(before, after, &map) {
            return Ok(false);
        }
        if same_base
            && !before.identity.is_binary
            && before.lines.is_empty()
            && after.lines.is_empty()
            && (before.previous_path.is_some() || after.previous_path.is_some())
            && let (Some(before_blob), Some(after_blob)) = (&before.identity.blob, &after.identity.blob)
            && before_blob != after_blob
        {
            return Err(format!(
                "could not compare renamed file {}: contents changed without a text patch",
                after.path
            ));
        }
        if !same_contribution(before, after, same_base) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn changed_paths_for_comparison(comparison: &RangeDiff) -> Vec<String> {
    let before = reviewable_authored_files(&comparison.before.files);
    let after = reviewable_authored_files(&comparison.after.files);
    let map = applicable_main_renames(comparison);
    let same_base = comparison.before.merge_base == comparison.after.merge_base;
    changed_paths_with_map(&before, &after, &map, same_base)
}

pub(super) fn changed_paths(before: &[AuthoredFile], after: &[AuthoredFile], same_base: bool) -> Vec<String> {
    changed_paths_with_map(before, after, &HashMap::new(), same_base)
}

fn changed_paths_with_map(
    before: &[AuthoredFile],
    after: &[AuthoredFile],
    map: &HashMap<String, String>,
    same_base: bool,
) -> Vec<String> {
    match pair_files(before, after, map) {
        Ok(pairs) => {
            let mut names = BTreeSet::new();
            for pair in pairs {
                match (&pair.before, &pair.after) {
                    (Some(before), Some(after))
                        if preserves_identity(before, after, map) && same_contribution(before, after, same_base) => {}
                    (Some(before), Some(after)) => {
                        names.insert(after.path.clone());
                        if before.path != after.path {
                            names.insert(before.path.clone());
                        }
                    }
                    (Some(file), None) | (None, Some(file)) => {
                        names.insert(file.path.clone());
                    }
                    (None, None) => {}
                }
            }
            names.into_iter().collect()
        }
        Err(reason) => involved_paths(before, after, &reason),
    }
}

pub(super) fn preserves_identity(before: &AuthoredFile, after: &AuthoredFile, map: &HashMap<String, String>) -> bool {
    mapped_dest(before, map) == after.path
        && mapped_origin(before, map) == origin_of(after)
        && before.status == after.status
        && before.identity.is_binary == after.identity.is_binary
}

pub(super) struct Pair {
    pub(super) before: Option<AuthoredFile>,
    pub(super) after: Option<AuthoredFile>,
}

pub(super) fn pair_files(
    before: &[AuthoredFile],
    after: &[AuthoredFile],
    map: &HashMap<String, String>,
) -> Result<Vec<Pair>, String> {
    // Match exact unchanged entries first so identical add+delete files present
    // on both sides do not enter coalescing and trigger false ambiguity.
    let mut pairs = Vec::new();
    let mut matched_after = vec![false; after.len()];
    let mut rem_before = Vec::new();
    for file in before {
        if let Some(after_idx) = after
            .iter()
            .enumerate()
            .position(|(idx, candidate)| !matched_after[idx] && candidate == file)
        {
            matched_after[after_idx] = true;
            pairs.push(Pair {
                before: Some(file.clone()),
                after: Some(after[after_idx].clone()),
            });
        } else {
            rem_before.push(file.clone());
        }
    }
    let rem_after: Vec<AuthoredFile> = after
        .iter()
        .enumerate()
        .filter(|&(idx, _)| !matched_after[idx])
        .map(|(_, file)| file.clone())
        .collect();

    let before = coalesce_add_delete(rem_before)?;
    let after = coalesce_add_delete(rem_after)?;
    let mut after_idx: Vec<Option<AuthoredFile>> = after.into_iter().map(Some).collect();
    let mut used_before = vec![false; before.len()];

    for (index, file) in before.iter().enumerate() {
        let origin = mapped_origin(file, map);
        let dest = mapped_dest(file, map);
        if let Some(after_index) = unique_index(&after_idx, |candidate| {
            origin_of(candidate) == origin && candidate.path == dest
        })? {
            used_before[index] = true;
            pairs.push(Pair {
                before: Some(file.clone()),
                after: after_idx[after_index].take(),
            });
        }
    }

    for (index, file) in before.iter().enumerate() {
        if used_before[index] {
            continue;
        }
        let origin = mapped_origin(file, map);
        if let Some(after_index) = unique_index(&after_idx, |candidate| origin_of(candidate) == origin)? {
            used_before[index] = true;
            pairs.push(Pair {
                before: Some(file.clone()),
                after: after_idx[after_index].take(),
            });
        }
    }

    for (index, file) in before.iter().enumerate() {
        if used_before[index] {
            continue;
        }
        let dest = mapped_dest(file, map);
        match unique_index(&after_idx, |candidate| candidate.path == dest)? {
            Some(after_index) => {
                used_before[index] = true;
                pairs.push(Pair {
                    before: Some(file.clone()),
                    after: after_idx[after_index].take(),
                });
            }
            None => {
                used_before[index] = true;
                pairs.push(Pair {
                    before: Some(file.clone()),
                    after: None,
                });
            }
        }
    }

    for leftover in after_idx.into_iter().flatten() {
        pairs.push(Pair {
            before: None,
            after: Some(leftover),
        });
    }
    Ok(pairs)
}

fn unique_index(
    files: &[Option<AuthoredFile>],
    matches: impl Fn(&AuthoredFile) -> bool,
) -> Result<Option<usize>, String> {
    let mut found = None;
    for (index, file) in files.iter().enumerate() {
        let Some(file) = file else {
            continue;
        };
        if !matches(file) {
            continue;
        }
        if found.is_some() {
            return Err(format!(
                "rename pairing is ambiguous for {}: approved and repaired diffs paired it differently and the contents cannot be matched",
                file.path
            ));
        }
        found = Some(index);
    }
    Ok(found)
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Fingerprint {
    Text(Vec<String>),
    Binary(String),
}

fn coalesce_add_delete(files: Vec<AuthoredFile>) -> Result<Vec<AuthoredFile>, String> {
    let mut removed = Vec::new();
    let mut added = Vec::new();
    let mut rest = Vec::new();
    for file in files {
        match file.status.as_str() {
            "removed" => removed.push(file),
            "added" => added.push(file),
            _ => rest.push(file),
        }
    }
    if removed.is_empty() || added.is_empty() {
        rest.extend(removed);
        rest.extend(added);
        return Ok(rest);
    }

    let removed_groups = group_by_fingerprint(&removed);
    let added_groups = group_by_fingerprint(&added);
    let mut used_removed = HashSet::new();
    let mut used_added = HashSet::new();

    for (fingerprint, removed_indexes) in &removed_groups {
        let Some(added_indexes) = added_groups.get(fingerprint) else {
            continue;
        };
        if removed_indexes.len() == 1 && added_indexes.len() == 1 {
            let removed_file = &removed[removed_indexes[0]];
            let added_file = &added[added_indexes[0]];
            rest.push(coalesced_rename(removed_file, added_file));
            used_removed.insert(removed_indexes[0]);
            used_added.insert(added_indexes[0]);
            continue;
        }
        if removed_indexes.len() > 1 && added_indexes.len() > 1 {
            let path = added[added_indexes[0]].path.as_str();
            return Err(format!(
                "rename pairing is ambiguous for {path}: multiple files with the same contents could be the rename, and GitHub did not choose a unique pairing"
            ));
        }
    }

    rest.extend(
        removed
            .into_iter()
            .enumerate()
            .filter_map(|(index, file)| (!used_removed.contains(&index)).then_some(file)),
    );
    rest.extend(
        added
            .into_iter()
            .enumerate()
            .filter_map(|(index, file)| (!used_added.contains(&index)).then_some(file)),
    );
    Ok(rest)
}

fn group_by_fingerprint(files: &[AuthoredFile]) -> BTreeMap<Fingerprint, Vec<usize>> {
    let mut groups = BTreeMap::<Fingerprint, Vec<usize>>::new();
    for (index, file) in files.iter().enumerate() {
        if let Some(fingerprint) = content_fingerprint(file) {
            groups.entry(fingerprint).or_default().push(index);
        }
    }
    groups
}

fn content_fingerprint(file: &AuthoredFile) -> Option<Fingerprint> {
    if file.identity.is_binary {
        return file.identity.blob.clone().map(Fingerprint::Binary);
    }
    if file.lines.is_empty() {
        return None;
    }
    Some(Fingerprint::Text(
        file.lines
            .iter()
            .map(|line| line.get(1..).unwrap_or(line.as_str()).to_owned())
            .collect(),
    ))
}

fn coalesced_rename(removed: &AuthoredFile, added: &AuthoredFile) -> AuthoredFile {
    let is_binary = removed.identity.is_binary || added.identity.is_binary;
    let pure_move =
        content_fingerprint(removed).is_some() && content_fingerprint(removed) == content_fingerprint(added);
    AuthoredFile {
        path: added.path.clone(),
        previous_path: Some(removed.path.clone()),
        status: "renamed".into(),
        lines: if pure_move {
            Vec::new()
        } else {
            removed.lines.iter().chain(&added.lines).cloned().collect()
        },
        identity: AuthoredIdentity {
            blob: if pure_move {
                added.identity.blob.clone().or_else(|| removed.identity.blob.clone())
            } else {
                None
            },
            is_binary,
            pure_rename_verified: pure_move && !is_binary,
        },
    }
}

pub(super) fn applicable_main_renames(comparison: &RangeDiff) -> HashMap<String, String> {
    let Some(main) = &comparison.current_main else {
        return HashMap::new();
    };
    if main.merge_base != comparison.before.merge_base || main.head != comparison.after.merge_base {
        // Main's latest changes are not necessarily incorporated in this repair.
        return HashMap::new();
    }
    rename_map(Some(&main.files))
}

fn rename_map(main: Option<&[FilePatch]>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(files) = main else {
        return map;
    };
    for file in files {
        if file.status == "renamed"
            && let Some(previous) = file.previous_path.as_deref()
            && !previous.trim().is_empty()
        {
            map.insert(previous.to_owned(), file.path.clone());
        }
    }
    map
}

pub(super) fn apply_map(path: &str, map: &HashMap<String, String>) -> String {
    let mut current = path.to_owned();
    let mut seen = HashSet::new();
    while let Some(next) = map.get(&current) {
        if !seen.insert(current.clone()) {
            break;
        }
        current = next.clone();
    }
    current
}

fn origin_of(file: &AuthoredFile) -> &str {
    file.previous_path.as_deref().unwrap_or(&file.path)
}

fn mapped_origin(file: &AuthoredFile, map: &HashMap<String, String>) -> String {
    apply_map(origin_of(file), map)
}

fn mapped_dest(file: &AuthoredFile, map: &HashMap<String, String>) -> String {
    apply_map(&file.path, map)
}

fn is_pure_text_rename(file: &AuthoredFile) -> bool {
    !file.identity.is_binary
        && file.lines.is_empty()
        && file.previous_path.is_some()
        && matches!(file.status.as_str(), "renamed" | "copied")
        && file.identity.pure_rename_verified
}

pub(super) fn same_contribution(before: &AuthoredFile, after: &AuthoredFile, same_base: bool) -> bool {
    before.status == after.status
        && before.identity.is_binary == after.identity.is_binary
        && before.lines == after.lines
        && blobs_agree(before, after, same_base)
}

/// Blob identity is compared unconditionally for binary files and whenever both
/// sides share a merge base. Across different merge bases, a verified 100% pure
/// non-binary rename on both sides is unchanged relative to its own baseline
/// even when main edited the moved file.
fn blobs_agree(before: &AuthoredFile, after: &AuthoredFile, same_base: bool) -> bool {
    if before.identity.is_binary || after.identity.is_binary {
        return before.identity.blob == after.identity.blob;
    }
    if !same_base && is_pure_text_rename(before) && is_pure_text_rename(after) {
        return true;
    }
    match (&before.identity.blob, &after.identity.blob) {
        (Some(before_blob), Some(after_blob)) => before_blob == after_blob,
        (None, None) => true,
        _ => is_pure_text_rename(before) && is_pure_text_rename(after),
    }
}

fn involved_paths(before: &[AuthoredFile], after: &[AuthoredFile], reason: &str) -> Vec<String> {
    let mut names = BTreeSet::new();
    for file in before.iter().chain(after) {
        names.insert(file.path.clone());
        if let Some(previous) = &file.previous_path {
            names.insert(previous.clone());
        }
    }
    if names.is_empty() {
        names.insert(reason.to_owned());
    }
    names.into_iter().collect()
}
