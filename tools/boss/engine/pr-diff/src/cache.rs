//! Bounded in-memory LRU cache for PR diff snapshots.
//!
//! Entries are keyed by `(canonical_pr_url, head_sha)` and validated against
//! `base_sha` on lookup so a moved base invalidates the cached snapshot even
//! when `head_sha` is unchanged. Storing a new snapshot for a PR evicts any
//! older head for the same PR. Nothing is ever written to disk.

use std::collections::HashMap;

use boss_protocol::{PrDiffFile, PrDiffView};

/// Default maximum number of PR diffs held in memory.
pub const DEFAULT_MAX_ENTRIES: usize = 64;

/// Default maximum approximate memory footprint across all cached PR diffs.
pub const DEFAULT_MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    pr_url: String,
    head_sha: String,
}

#[derive(Debug, Clone)]
struct CacheEntry {
    diff: PrDiffView,
    approx_bytes: usize,
    last_used: u64,
}

pub(crate) struct PrDiffCache {
    max_entries: usize,
    max_bytes: usize,
    total_bytes: usize,
    clock: u64,
    entries: HashMap<CacheKey, CacheEntry>,
}

impl PrDiffCache {
    /// Read one immutable snapshot's file metadata without invalidating a newer
    /// snapshot when an older viewer asks for contents.
    pub(crate) fn file(&self, pr_url: &str, base: &str, head: &str, path: &str) -> Option<PrDiffFile> {
        self.entries
            .get(&CacheKey {
                pr_url: pr_url.to_owned(),
                head_sha: head.to_owned(),
            })
            .filter(|entry| entry.diff.base_sha == base)?
            .diff
            .files
            .iter()
            .find(|file| file.path == path)
            .cloned()
    }

    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            total_bytes: 0,
            clock: 0,
            entries: HashMap::new(),
        }
    }

    /// Look up a cached diff for `(pr_url, head_sha)`. If the entry exists
    /// with a matching `base_sha`, bumps its LRU recency and returns a clone.
    /// If `base_sha` moved, invalidates the stale entry and returns `None`.
    pub(crate) fn get(&mut self, pr_url: &str, head_sha: &str, base_sha: &str) -> Option<PrDiffView> {
        let key = CacheKey {
            pr_url: pr_url.to_owned(),
            head_sha: head_sha.to_owned(),
        };
        let matches_base = self.entries.get(&key).map(|entry| entry.diff.base_sha == base_sha)?;
        if !matches_base {
            if let Some(removed) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        let entry = self.entries.get_mut(&key)?;
        entry.last_used = tick;
        Some(entry.diff.clone())
    }

    /// Evict all cached entries for `pr_url` (e.g. when its head or base moves
    /// or on explicit refresh).
    pub(crate) fn invalidate_pr(&mut self, pr_url: &str) {
        let keys: Vec<CacheKey> = self.entries.keys().filter(|k| k.pr_url == pr_url).cloned().collect();
        for key in keys {
            if let Some(removed) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
    }

    /// Insert a freshly fetched diff, replacing any prior head for the same PR
    /// and evicting least-recently-used entries to stay within bounds.
    pub(crate) fn insert(&mut self, diff: PrDiffView) {
        self.invalidate_pr(&diff.pr_url);
        let approx_bytes = estimate_diff_bytes(&diff);
        if self.max_entries == 0 || approx_bytes > self.max_bytes {
            return;
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= self.max_entries
                || self.total_bytes.saturating_add(approx_bytes) > self.max_bytes)
        {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.approx_bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let key = CacheKey {
            pr_url: diff.pr_url.clone(),
            head_sha: diff.head_sha.clone(),
        };
        self.total_bytes = self.total_bytes.saturating_add(approx_bytes);
        self.entries.insert(
            key,
            CacheEntry {
                diff,
                approx_bytes,
                last_used: self.clock,
            },
        );
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

pub(crate) fn estimate_diff_bytes(diff: &PrDiffView) -> usize {
    let header = diff.pr_url.len() + diff.base_sha.len() + diff.head_sha.len() + diff.fetched_at.len();
    let files: usize = diff.files.iter().map(estimate_file_bytes).sum();
    header.saturating_add(files)
}

fn estimate_file_bytes(file: &PrDiffFile) -> usize {
    file.path.len()
        + file.previous_path.as_ref().map_or(0, String::len)
        + file.patch.as_ref().map_or(0, String::len)
        + 64
}
