//! Immutable file-side reads, independent of the agent's paged read tracking.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use boss_protocol::{
    PrFileContent, PrFileContentMissingReason, PrFileContents, PrFileContentsQuery, PrFileContentsSides,
};

use crate::single_flight::Flights;
use crate::{CanonicalPrId, GhPrFileSource, PrDiffApiError, PrDiffError, PrDiffService, PrFileSource, check_traffic};

/// Survey of mono#4984, #5144, #5141, #5139 and #5136: peak side 197,609
/// bytes, peak combined old/new set 2,436,148 bytes. These bounds leave over
/// 5x per-side and 6x per-snapshot headroom; the cache also caps small entries.
/// Natural client demand on a 30-file cold open is 30 in-flight when uncapped;
/// the production cap of 6 is a throttle below that peak so a jump and a
/// neighbour viewport fit without waiting on a full snapshot. Six concurrent
/// 1 MiB files are 6 MiB, well under this 16 MiB bound. Live #4984 old sides
/// peaked at 196 KiB (`Cargo.lock`).
pub const MAX_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_CONTENTS_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 512;

/// Reuse the existing immutable file transport, adding merge-base resolution.
#[async_trait]
pub trait PrContentsSource: PrFileSource {
    async fn merge_base(&self, pr: &CanonicalPrId, base: &str, head: &str) -> Result<String, PrDiffApiError>;
}

#[async_trait]
impl PrContentsSource for GhPrFileSource {
    async fn merge_base(&self, pr: &CanonicalPrId, base: &str, head: &str) -> Result<String, PrDiffApiError> {
        crate::binding::fetch_merge_base(pr, base, head).await
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    MergeBase { pr: String, base: String, head: String },
    File { pr: String, commit: String, path: String },
}

impl Key {
    fn bytes(&self) -> usize {
        match self {
            Self::MergeBase { pr, base, head } => pr.len() + base.len() + head.len(),
            Self::File { pr, commit, path } => pr.len() + commit.len() + path.len(),
        }
    }
}

#[derive(Clone)]
enum Value {
    MergeBase(String),
    File(PrFileContent),
}

struct Cache {
    entries: VecDeque<(Key, Arc<Value>, usize)>,
    bytes: usize,
    max_bytes: usize,
}

impl Cache {
    fn get(&mut self, key: &Key) -> Option<Arc<Value>> {
        let index = self.entries.iter().position(|(cached, _, _)| cached == key)?;
        let entry = self.entries.remove(index)?;
        let value = entry.1.clone();
        self.entries.push_back(entry);
        Some(value)
    }

    fn insert(&mut self, key: Key, value: Arc<Value>) {
        let payload = match value.as_ref() {
            Value::MergeBase(sha) => sha.len(),
            Value::File(PrFileContent::Text { text }) => text.len(),
            Value::File(PrFileContent::Missing { .. }) => 0,
        };
        // Include owned keys and entry overhead, including negative results.
        let bytes = key.bytes() + payload + 256;
        if bytes > self.max_bytes {
            return;
        }
        while self.bytes + bytes > self.max_bytes || self.entries.len() >= MAX_CACHE_ENTRIES {
            if let Some((_, _, removed)) = self.entries.pop_front() {
                self.bytes -= removed;
            }
        }
        self.bytes += bytes;
        self.entries.push_back((key, value, bytes));
    }
}

/// Uses the diff service's validated inventory; an evicted or superseded
/// snapshot returns an error so the client can reload its diff. No live PR
/// metadata call is made for each file. Both caches are memory-only.
pub struct PrFileContentsService {
    diff: Arc<PrDiffService>,
    source: Arc<dyn PrContentsSource>,
    cache: Mutex<Cache>,
    flights: Flights<Key, Result<Arc<Value>, PrDiffError>>,
    max_file_bytes: usize,
}

impl PrFileContentsService {
    pub fn new(diff: Arc<PrDiffService>) -> Self {
        Self::with_source(diff, Arc::new(GhPrFileSource))
    }

    pub fn with_source(diff: Arc<PrDiffService>, source: Arc<dyn PrContentsSource>) -> Self {
        Self {
            diff,
            source,
            cache: Mutex::new(Cache {
                entries: VecDeque::new(),
                bytes: 0,
                max_bytes: MAX_CONTENTS_CACHE_BYTES,
            }),
            flights: Flights::default(),
            max_file_bytes: MAX_FILE_BYTES,
        }
    }

    pub async fn get(&self, query: &PrFileContentsQuery) -> Result<PrFileContents, PrDiffError> {
        let pr = CanonicalPrId::parse(&query.pr_url)?;
        check_traffic()?;
        let file = self
            .diff
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file(&pr.canonical_url, &query.base_sha, &query.head_sha, &query.path)
            .ok_or_else(|| {
                PrDiffError::InvalidResponse(
                    "File is not in a retained PR snapshot; reload the diff with get_pr_diff".into(),
                )
            })?;
        let mut old = None;
        let mut new = None;
        let mut merge_base = None;
        if query.sides != PrFileContentsSides::New {
            let value = self
                .read(
                    &pr,
                    Key::MergeBase {
                        pr: pr.canonical_url.clone(),
                        base: query.base_sha.clone(),
                        head: query.head_sha.clone(),
                    },
                )
                .await?;
            let Value::MergeBase(commit) = value.as_ref() else {
                unreachable!()
            };
            merge_base = Some(commit.clone());
            old = Some(
                self.file(&pr, commit, file.previous_path.as_deref().unwrap_or(&file.path))
                    .await?,
            );
        }
        if query.sides != PrFileContentsSides::Old {
            new = Some(self.file(&pr, &query.head_sha, &file.path).await?);
        }
        Ok(PrFileContents::builder()
            .pr_url(pr.canonical_url)
            .base_sha(&query.base_sha)
            .head_sha(&query.head_sha)
            .path(&file.path)
            .maybe_merge_base_sha(merge_base)
            .maybe_old(old)
            .maybe_new(new)
            .build())
    }

    async fn file(&self, pr: &CanonicalPrId, commit: &str, path: &str) -> Result<PrFileContent, PrDiffError> {
        let value = self
            .read(
                pr,
                Key::File {
                    pr: pr.canonical_url.clone(),
                    commit: commit.into(),
                    path: path.into(),
                },
            )
            .await?;
        let Value::File(content) = value.as_ref() else {
            unreachable!()
        };
        Ok(content.clone())
    }

    async fn read(&self, pr: &CanonicalPrId, key: Key) -> Result<Arc<Value>, PrDiffError> {
        self.flights
            .run(key.clone(), || async {
                check_traffic()?;
                if let Some(value) = self.cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
                    return Ok(value);
                }
                let value = match &key {
                    Key::MergeBase { base, head, .. } => Value::MergeBase(
                        self.diff
                            .run_with_retry(|| self.source.merge_base(pr, base, head))
                            .await?,
                    ),
                    Key::File { commit, path, .. } => {
                        let bytes = self
                            .diff
                            .run_with_retry(|| self.source.fetch_file(pr, path, commit))
                            .await?;
                        Value::File(classify_content(bytes, self.max_file_bytes))
                    }
                };
                let value = Arc::new(value);
                self.cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key.clone(), value.clone());
                Ok(value)
            })
            .await
    }
}

fn classify_content(bytes: Option<Vec<u8>>, limit: usize) -> PrFileContent {
    use PrFileContentMissingReason::{Absent, NotText, TooLarge};
    let reason = match bytes {
        None => Absent,
        Some(bytes) if bytes.len() > limit => TooLarge,
        Some(bytes) if bytes.contains(&0) => NotText,
        Some(bytes) => match String::from_utf8(bytes) {
            Ok(text) => return PrFileContent::Text { text },
            Err(_) => NotText,
        },
    };
    PrFileContent::Missing { reason }
}

#[cfg(test)]
mod tests;
