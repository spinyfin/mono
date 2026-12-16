//! Complete reads of a pull request's files, one bounded page at a time.
//!
//! An agent harness shows only the opening of a command's output once that
//! output passes a size cap, and gives no error. A long document therefore has
//! to be handed over in pages that each fit under the cap, and whoever relies
//! on the document having been read needs to know which pages were handed over.
//! [`PrFileReader`] does both: it splits text so every page fits and
//! concatenating the pages reproduces the text, and it remembers the pages
//! served to the current [`PrFileReadSession`].

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use boss_protocol::{GatekeeperPrFilePage, PrDiffFileStatus, PrDiffView};

use crate::{CanonicalPrId, PrDiffApiError, PrDiffError, PrDiffService, classify_io_error, classify_stderr};

/// One reader whose progress is tracked. A restarted coordinator has a new
/// token and no memory of earlier pages, so it starts with nothing read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrFileReadSession {
    pub event_id: String,
    pub spawn_token: String,
}

/// Why a page could not be served.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PrFileError {
    #[error(transparent)]
    Github(#[from] PrDiffError),
    #[error("`{path}` is not among the files changed by {pr_url}; omit the path to list them")]
    NotInPullRequest { path: String, pr_url: String },
    #[error("`{path}` is deleted by the pull request, so it has no text at the head commit")]
    Deleted { path: String },
    #[error("`{path}` was not found at head commit {head_sha}")]
    MissingAtHead { path: String, head_sha: String },
    #[error("`{path}` is not UTF-8 text and cannot be read as a document")]
    NotText { path: String },
    #[error("page {page} does not exist; pages run from 1 to {total_pages}")]
    PageOutOfRange { page: u32, total_pages: u32 },
}

/// How much of a file a session has been given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadCoverage {
    Unread,
    Partial { unread_pages: Vec<u32>, total_pages: u32 },
    Complete,
}

/// Transport for a file's exact bytes at an immutable commit.
#[async_trait]
pub trait PrFileSource: Send + Sync {
    /// `Ok(None)` when the path does not exist at `head_sha`.
    async fn fetch_file(
        &self,
        pr: &CanonicalPrId,
        path: &str,
        head_sha: &str,
    ) -> Result<Option<Vec<u8>>, PrDiffApiError>;
}

/// Production [`PrFileSource`] backed by the GitHub Contents API.
pub struct GhPrFileSource;

#[async_trait]
impl PrFileSource for GhPrFileSource {
    async fn fetch_file(
        &self,
        pr: &CanonicalPrId,
        path: &str,
        head_sha: &str,
    ) -> Result<Option<Vec<u8>>, PrDiffApiError> {
        boss_github::contents::fetch_repo_file_bytes(&pr.owner, &pr.repo, path, head_sha)
            .await
            .map_err(|err| match err.downcast::<std::io::Error>() {
                Ok(io) => classify_io_error(io),
                Err(err) => classify_stderr(&format!("{err:#}")),
            })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FileKey {
    pr_url: String,
    head_sha: String,
    path: String,
}

impl FileKey {
    fn new(pr: &PrDiffView, path: &str) -> Self {
        Self {
            pr_url: pr.pr_url.clone(),
            head_sha: pr.head_sha.clone(),
            path: path.to_owned(),
        }
    }
}

struct PageProgress {
    total_pages: u32,
    served: BTreeSet<u32>,
}

struct SessionProgress {
    session: PrFileReadSession,
    files: HashMap<FileKey, PageProgress>,
    /// Text of the file read last, so paging through a document fetches it once.
    latest: Option<(FileKey, Arc<str>)>,
}

/// Serves pages of a pull request's files at its live head and tracks which
/// pages the current session received. Only one session is tracked at a time,
/// which bounds memory; a new session starts with nothing read.
pub struct PrFileReader {
    diff: Arc<PrDiffService>,
    source: Arc<dyn PrFileSource>,
    progress: Mutex<Option<SessionProgress>>,
}

impl PrFileReader {
    pub fn new(diff: Arc<PrDiffService>) -> Self {
        Self::with_source(diff, Arc::new(GhPrFileSource))
    }

    pub fn with_source(diff: Arc<PrDiffService>, source: Arc<dyn PrFileSource>) -> Self {
        Self {
            diff,
            source,
            progress: Mutex::new(None),
        }
    }

    /// The pull request's changed files at its live head.
    pub async fn changed_files(&self, pr_url: &str) -> Result<PrDiffView, PrFileError> {
        Ok(self.diff.get_pr_diff(pr_url, false).await?)
    }

    /// Serve one 1-based page of `path` at the live head, or of the changed
    /// file list when `path` is absent.
    pub async fn read_page(
        &self,
        session: &PrFileReadSession,
        pr_url: &str,
        path: Option<&str>,
        page: u32,
    ) -> Result<GatekeeperPrFilePage, PrFileError> {
        self.begin(session);
        let pr = self.changed_files(pr_url).await?;
        let Some(path) = path else {
            return build_page(&pr, None, &list_changed_files(&pr), page);
        };
        let Some(file) = pr.files.iter().find(|file| file.path == path) else {
            return Err(PrFileError::NotInPullRequest {
                path: path.to_owned(),
                pr_url: pr.pr_url,
            });
        };
        if file.status == PrDiffFileStatus::Deleted {
            return Err(PrFileError::Deleted { path: path.to_owned() });
        }
        let text = self.text_at_head(session, &pr, path).await?;
        let served = build_page(&pr, Some(path), &text, page)?;
        self.record(session, &FileKey::new(&pr, path), &served);
        Ok(served)
    }

    /// How much of `path` at `pr`'s head this session has been given.
    pub fn coverage(&self, session: &PrFileReadSession, pr: &PrDiffView, path: &str) -> ReadCoverage {
        let progress = self.lock();
        let Some(file) = progress
            .as_ref()
            .filter(|progress| progress.session == *session)
            .and_then(|progress| progress.files.get(&FileKey::new(pr, path)))
        else {
            return ReadCoverage::Unread;
        };
        let unread_pages: Vec<u32> = (1..=file.total_pages)
            .filter(|page| !file.served.contains(page))
            .collect();
        if unread_pages.is_empty() {
            ReadCoverage::Complete
        } else {
            ReadCoverage::Partial {
                unread_pages,
                total_pages: file.total_pages,
            }
        }
    }

    async fn text_at_head(
        &self,
        session: &PrFileReadSession,
        pr: &PrDiffView,
        path: &str,
    ) -> Result<Arc<str>, PrFileError> {
        let key = FileKey::new(pr, path);
        let cached = self
            .lock()
            .as_ref()
            .and_then(|progress| progress.latest.as_ref())
            .filter(|(latest, _)| *latest == key)
            .map(|(_, text)| text.clone());
        if let Some(text) = cached {
            return Ok(text);
        }
        let id = CanonicalPrId::parse(&pr.pr_url)?;
        let bytes = self
            .diff
            .run_with_retry(|| self.source.fetch_file(&id, path, &pr.head_sha))
            .await?
            .ok_or_else(|| PrFileError::MissingAtHead {
                path: path.to_owned(),
                head_sha: pr.head_sha.clone(),
            })?;
        // Lossy decoding would present altered text as the document.
        let text: Arc<str> = String::from_utf8(bytes)
            .map_err(|_| PrFileError::NotText { path: path.to_owned() })?
            .into();
        if let Some(progress) = self.lock().as_mut().filter(|progress| progress.session == *session) {
            progress.latest = Some((key, text.clone()));
        }
        Ok(text)
    }

    /// Start tracking `session`, dropping any earlier session's progress.
    fn begin(&self, session: &PrFileReadSession) {
        let mut progress = self.lock();
        if progress.as_ref().is_none_or(|progress| progress.session != *session) {
            *progress = Some(SessionProgress {
                session: session.clone(),
                files: HashMap::new(),
                latest: None,
            });
        }
    }

    fn record(&self, session: &PrFileReadSession, key: &FileKey, page: &GatekeeperPrFilePage) {
        // A read that outlived its session must not count for the next one.
        if let Some(progress) = self.lock().as_mut().filter(|progress| progress.session == *session) {
            progress
                .files
                .entry(key.clone())
                .or_insert_with(|| PageProgress {
                    total_pages: page.total_pages,
                    served: BTreeSet::new(),
                })
                .served
                .insert(page.page);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<SessionProgress>> {
        self.progress.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn list_changed_files(pr: &PrDiffView) -> String {
    pr.files
        .iter()
        .map(|file| {
            let status = match file.status {
                PrDiffFileStatus::Added => "added",
                PrDiffFileStatus::Deleted => "deleted",
                PrDiffFileStatus::Renamed => "renamed",
                PrDiffFileStatus::Modified => "modified",
            };
            format!("{status} +{} -{} {}\n", file.additions, file.deletions, file.path)
        })
        .collect()
}

fn build_page(pr: &PrDiffView, path: Option<&str>, text: &str, page: u32) -> Result<GatekeeperPrFilePage, PrFileError> {
    let pages = split_pages(text, GatekeeperPrFilePage::MAX_CONTENT_JSON_BYTES);
    let total_pages = u32::try_from(pages.len()).unwrap_or(u32::MAX);
    let content = page
        .checked_sub(1)
        .and_then(|index| pages.get(index as usize))
        .ok_or(PrFileError::PageOutOfRange { page, total_pages })?;
    Ok(GatekeeperPrFilePage::builder()
        .pr_url(pr.pr_url.as_str())
        .content(*content)
        .head_sha(pr.head_sha.as_str())
        .page(page)
        .total_bytes(text.len() as u64)
        .total_pages(total_pages)
        .maybe_path(path)
        .build())
}

/// Bytes `c` takes inside a `serde_json` string.
fn json_len(c: char) -> usize {
    match c {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        c if c < ' ' => 6,
        c => c.len_utf8(),
    }
}

/// Split `text` into consecutive slices whose JSON-escaped size is at most
/// `limit` (at least 6), preferring line boundaries and splitting inside a
/// line only when that line alone exceeds the limit. Empty text is one empty
/// page, so an empty file can still be read in full.
fn split_pages(text: &str, limit: usize) -> Vec<&str> {
    let mut pages = Vec::new();
    let mut start = 0;
    let mut used = 0;
    // Start of the current line, and the part of `used` that precedes it.
    let mut line = 0;
    let mut used_before_line = 0;
    for (index, c) in text.char_indices() {
        let cost = json_len(c);
        while used + cost > limit {
            let cut = if line > start { line } else { index };
            used = if cut == line { used - used_before_line } else { 0 };
            pages.push(&text[start..cut]);
            start = cut;
            used_before_line = 0;
        }
        used += cost;
        if c == '\n' {
            line = index + 1;
            used_before_line = used;
        }
    }
    if start < text.len() || pages.is_empty() {
        pages.push(&text[start..]);
    }
    pages
}

#[cfg(test)]
mod tests;
