//! Stable plan entry matching, content and dependency diffs, and correction summaries.

use boss_protocol::{PlanEntryContinuation, ProjectPlan, ProjectPlanEntry};
use std::collections::{HashMap, HashSet};

/// How one new entry relates to one old entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryFate {
    Unchanged,
    Changed,
    Added,
    Dropped,
}

#[derive(Debug, Clone, PartialEq, Eq, bon::Builder)]
#[builder(on(String, into))]
pub struct MatchedEntry {
    pub key: String,
    pub fate: EntryFate,
    pub old_index: Option<usize>,
    pub new_index: Option<usize>,
    pub edges_changed: bool,
    /// Mapping key of the new entry. It differs from `key` when a plan
    /// without ids is corrected into one with ids.
    pub new_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanDiff {
    pub matched: Vec<MatchedEntry>,
}

impl PlanDiff {
    pub fn summary(&self) -> String {
        let mut updates = 0usize;
        let mut adds = 0usize;
        let mut archives = 0usize;
        for entry in &self.matched {
            match entry.fate {
                EntryFate::Changed => updates += 1,
                EntryFate::Added => adds += 1,
                EntryFate::Dropped => archives += 1,
                EntryFate::Unchanged if entry.edges_changed => updates += 1,
                EntryFate::Unchanged => {}
            }
        }
        format_correction_summary(updates, adds, archives)
    }
}

pub fn format_correction_summary(updates: usize, adds: usize, archives: usize) -> String {
    let mut parts = Vec::new();
    if updates > 0 {
        parts.push(format!(
            "updates {updates} {}",
            if updates == 1 { "task" } else { "tasks" }
        ));
    }
    if adds > 0 {
        parts.push(format!("adds {adds}"));
    }
    if archives > 0 {
        parts.push(format!("archives {archives}"));
    }
    if parts.is_empty() {
        "does not change planned tasks".to_owned()
    } else {
        parts.join(", ")
    }
}

fn trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

pub fn entry_id(entry: &ProjectPlanEntry) -> Option<&str> {
    trimmed(entry.id.as_deref())
}

fn new_identity(entry: &ProjectPlanEntry) -> String {
    if let Some(id) = entry_id(entry) {
        return id.to_owned();
    }
    if let Some(handle) = trimmed(entry.handle.as_deref()) {
        return handle.to_owned();
    }
    entry.title.trim().to_owned()
}

pub fn mapping_key(entry: &ProjectPlanEntry) -> String {
    if let Some(id) = entry_id(entry) {
        return format!("id:{id}");
    }
    if let Some(handle) = trimmed(entry.handle.as_deref()) {
        return format!("handle:{handle}");
    }
    format!("title:{}", entry.title.trim())
}

fn old_lookup_keys(entry: &ProjectPlanEntry) -> Vec<String> {
    let mut keys = Vec::new();
    if let Some(handle) = trimmed(entry.handle.as_deref()) {
        keys.push(handle.to_owned());
    }
    let title = entry.title.trim();
    if !title.is_empty() && !keys.iter().any(|key| key == title) {
        keys.push(title.to_owned());
    }
    keys
}

fn resolve_edge_key(endpoint: &str, entries: &[ProjectPlanEntry], keys: &[String]) -> String {
    let endpoint = endpoint.trim();
    for (index, entry) in entries.iter().enumerate() {
        if entry.edge_aliases().any(|alias| alias == endpoint) || entry_id(entry) == Some(endpoint) {
            return keys[index].clone();
        }
    }
    format!("ext:{endpoint}")
}

/// Whether two matched entries describe the same work. `id` and `handle` are
/// identity, not content: adding them to an old plan changes nothing.
fn entry_content_eq(left: &ProjectPlanEntry, right: &ProjectPlanEntry) -> bool {
    left.target_repo_remote_url == right.target_repo_remote_url
        && left.title == right.title
        && left.kind == right.kind
        && left.deliverables == right.deliverables
        && left.likely_changed_files == right.likely_changed_files
        && left.estimated_changed_files == right.estimated_changed_files
        && left.estimated_changed_lines == right.estimated_changed_lines
        && left.generated_deletions == right.generated_deletions
        && left.effort == right.effort
        && left.reasoning == right.reasoning
        && left.description == right.description
        && left.ordinal == right.ordinal
        && left.deferred == right.deferred
}

/// An old entry index, the new entry index it continues as, and the mapping key.
pub type EntryPair = (Option<usize>, Option<usize>, String);

/// Match new entries onto old ones by stable id, or by a worker-stated
/// `continues` mapping when any old entry has no id. Never guesses titles.
pub fn match_plan_entries(
    old: &ProjectPlan,
    new: &ProjectPlan,
    continues: &[PlanEntryContinuation],
) -> Result<Vec<EntryPair>, String> {
    let all_old_have_ids = !old.entries.is_empty() && old.entries.iter().all(|entry| entry_id(entry).is_some());
    if all_old_have_ids {
        if !continues.is_empty() {
            return Err(
                "the stored plan already has entry ids; omit continues and keep those ids on the updated entries"
                    .to_owned(),
            );
        }
        let mut old_by_id: HashMap<&str, usize> = HashMap::new();
        for (index, entry) in old.entries.iter().enumerate() {
            let id = entry_id(entry).expect("checked");
            if old_by_id.insert(id, index).is_some() {
                return Err(format!("stored plan has duplicate entry id `{id}`"));
            }
        }
        let mut matched_old = HashSet::new();
        let mut pairs = Vec::new();
        for (new_index, entry) in new.entries.iter().enumerate() {
            match entry_id(entry) {
                Some(id) => {
                    if let Some(&old_index) = old_by_id.get(id) {
                        matched_old.insert(old_index);
                        pairs.push((Some(old_index), Some(new_index), mapping_key(entry)));
                    } else {
                        pairs.push((None, Some(new_index), mapping_key(entry)));
                    }
                }
                None => {
                    return Err(
                        "the stored plan has entry ids; keep those ids on updated entries and assign a new id to each added entry"
                            .to_owned(),
                    );
                }
            }
        }
        for (old_index, entry) in old.entries.iter().enumerate() {
            if !matched_old.contains(&old_index) {
                pairs.push((Some(old_index), None, mapping_key(entry)));
            }
        }
        return Ok(pairs);
    }

    if continues.is_empty() {
        return Err(
            "this plan updates entries that have no stable id; state which old entry each new one continues \
             in `continues` (handle or exact title). The engine does not guess from similar titles."
                .to_owned(),
        );
    }

    let mut old_by_label: HashMap<String, usize> = HashMap::new();
    for (index, entry) in old.entries.iter().enumerate() {
        for label in old_lookup_keys(entry) {
            if let Some(previous) = old_by_label.insert(label.clone(), index)
                && previous != index
            {
                return Err(format!(
                    "old plan entry `{label}` is not unique; give entries ids instead of matching by title"
                ));
            }
        }
    }
    let mut used_old = HashSet::new();
    let mut used_new: HashSet<String> = HashSet::new();
    let mut new_to_old: HashMap<usize, usize> = HashMap::new();
    let new_by_identity: HashMap<String, usize> = new
        .entries
        .iter()
        .enumerate()
        .map(|(index, entry)| (new_identity(entry), index))
        .collect();

    for (index, link) in continues.iter().enumerate() {
        let previous = link.previous.trim();
        let new_label = link.new.trim();
        if previous.is_empty() || new_label.is_empty() {
            return Err(format!("continues[{index}] needs both `new` and `previous`"));
        }
        let Some(&old_index) = old_by_label.get(previous) else {
            return Err(format!(
                "continues[{index}].previous `{previous}` does not match a stored entry handle or exact title"
            ));
        };
        if !used_old.insert(old_index) {
            return Err(format!(
                "continues[{index}].previous `{previous}` continues more than one new entry"
            ));
        }
        let Some(&new_index) = new_by_identity.get(new_label) else {
            return Err(format!(
                "continues[{index}].new `{new_label}` does not match a new entry id, handle, or exact title"
            ));
        };
        if !used_new.insert(new_label.to_owned()) {
            return Err(format!("continues[{index}].new `{new_label}` is listed more than once"));
        }
        new_to_old.insert(new_index, old_index);
    }

    for (old_index, old_entry) in old.entries.iter().enumerate() {
        if used_old.contains(&old_index) {
            continue;
        }
        for (new_index, new_entry) in new.entries.iter().enumerate() {
            if new_to_old.contains_key(&new_index) {
                continue;
            }
            let same_handle = match (
                trimmed(old_entry.handle.as_deref()),
                trimmed(new_entry.handle.as_deref()),
            ) {
                (Some(left), Some(right)) => left == right,
                _ => false,
            };
            let same_title = old_entry.title.trim() == new_entry.title.trim() && !old_entry.title.trim().is_empty();
            if same_handle || same_title {
                let label = trimmed(old_entry.handle.as_deref()).unwrap_or(old_entry.title.trim());
                return Err(format!(
                    "old entry `{label}` and a new entry share a handle or exact title but neither is listed in `continues`; state the continuation explicitly"
                ));
            }
        }
    }

    let mut pairs = Vec::new();
    for (new_index, entry) in new.entries.iter().enumerate() {
        if let Some(&old_index) = new_to_old.get(&new_index) {
            let key = mapping_key(&old.entries[old_index]);
            pairs.push((Some(old_index), Some(new_index), key));
        } else {
            pairs.push((None, Some(new_index), mapping_key(entry)));
        }
    }
    for (old_index, entry) in old.entries.iter().enumerate() {
        if !used_old.contains(&old_index) {
            pairs.push((Some(old_index), None, mapping_key(entry)));
        }
    }
    Ok(pairs)
}

pub fn diff_plan(
    old: &ProjectPlan,
    new: &ProjectPlan,
    continues: &[PlanEntryContinuation],
) -> Result<PlanDiff, String> {
    let pairs = match_plan_entries(old, new, continues)?;
    // Both edge sets are compared in one key space: a matched entry keeps its
    // old key, and only an added entry uses its own.
    let old_keys: Vec<String> = old.entries.iter().map(mapping_key).collect();
    let mut new_keys: Vec<String> = new.entries.iter().map(mapping_key).collect();
    for (old_index, new_index, _) in &pairs {
        match (old_index, new_index) {
            (Some(old_i), Some(new_i)) => new_keys[*new_i] = old_keys[*old_i].clone(),
            (None, Some(new_i)) if old_keys.contains(&new_keys[*new_i]) => {
                new_keys[*new_i] = format!("added:{}", new_keys[*new_i]);
            }
            _ => {}
        }
    }
    let mut old_edges: HashSet<(String, String)> = HashSet::new();
    for edge in &old.edges {
        old_edges.insert((
            resolve_edge_key(&edge.dependent, &old.entries, &old_keys),
            resolve_edge_key(&edge.prerequisite, &old.entries, &old_keys),
        ));
    }
    let mut new_edges: HashSet<(String, String)> = HashSet::new();
    for edge in &new.edges {
        new_edges.insert((
            resolve_edge_key(&edge.dependent, &new.entries, &new_keys),
            resolve_edge_key(&edge.prerequisite, &new.entries, &new_keys),
        ));
    }
    let mut matched = Vec::new();
    for (old_index, new_index, key) in pairs {
        let fate = match (old_index, new_index) {
            (Some(old_i), Some(new_i)) => {
                if entry_content_eq(&old.entries[old_i], &new.entries[new_i]) {
                    EntryFate::Unchanged
                } else {
                    EntryFate::Changed
                }
            }
            (None, Some(_)) => EntryFate::Added,
            (Some(_), None) => EntryFate::Dropped,
            (None, None) => continue,
        };
        let key = match (old_index, new_index) {
            (Some(old_i), _) => old_keys[old_i].clone(),
            (None, Some(new_i)) => new_keys[new_i].clone(),
            (None, None) => key,
        };
        // Incoming edges only: a successor being split or renamed does not
        // hold an otherwise unchanged prerequisite.
        let edges_changed = {
            let incoming = |edges: &HashSet<(String, String)>| -> HashSet<(String, String)> {
                edges
                    .iter()
                    .filter(|(dependent, _)| dependent == &key)
                    .cloned()
                    .collect()
            };
            incoming(&old_edges) != incoming(&new_edges)
        };
        matched.push(MatchedEntry {
            key,
            fate,
            old_index,
            new_index,
            edges_changed,
            new_key: new_index.map(|index| mapping_key(&new.entries[index])),
        });
    }
    Ok(PlanDiff { matched })
}

#[cfg(test)]
mod tests;
