use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use boss_github::pr_files::{PrComparisonRevision, PrFileInventoryEntry};

use super::*;
use crate::PrDiffSource;

const PR_URL: &str = "https://github.com/spinyfin/mono/pull/42";
const DOC: &str = "docs/design.md";
const LIMIT: usize = GatekeeperPrFilePage::MAX_CONTENT_JSON_BYTES;

/// A pull request whose files can be replaced by moving its head.
struct FakePr {
    head: Mutex<(String, HashMap<String, Vec<u8>>)>,
    statuses: Vec<(&'static str, &'static str)>,
    file_fetches: AtomicUsize,
}

impl FakePr {
    fn new(statuses: &[(&'static str, &'static str)]) -> Arc<Self> {
        Arc::new(Self {
            head: Mutex::new(("head1".into(), HashMap::new())),
            statuses: statuses.to_vec(),
            file_fetches: AtomicUsize::new(0),
        })
    }

    fn with_doc(text: &str) -> Arc<Self> {
        let pr = Self::new(&[(DOC, "added")]);
        pr.push("head1", DOC, text.as_bytes());
        pr
    }

    fn push(&self, head_sha: &str, path: &str, bytes: &[u8]) {
        let mut head = self.head.lock().unwrap();
        head.0 = head_sha.to_owned();
        head.1.insert(path.to_owned(), bytes.to_vec());
    }

    fn reader(self: &Arc<Self>) -> PrFileReader {
        PrFileReader::with_source(Arc::new(PrDiffService::with_source(self.clone())), self.clone())
    }
}

#[async_trait]
impl PrDiffSource for FakePr {
    async fn fetch_metadata(&self, _pr: &CanonicalPrId) -> Result<PrComparisonRevision, PrDiffApiError> {
        Ok(PrComparisonRevision {
            base_sha: "base1".into(),
            head_sha: self.head.lock().unwrap().0.clone(),
            changed_files: self.statuses.len() as u64,
        })
    }

    async fn fetch_files(
        &self,
        _pr: &CanonicalPrId,
        revision: &PrComparisonRevision,
    ) -> Result<Vec<PrFileInventoryEntry>, PrDiffApiError> {
        let entry = |(path, status): &(&str, &str)| {
            PrFileInventoryEntry::builder()
                .filename(*path)
                .contents_ref(revision.head_sha.as_str())
                .status(*status)
                .additions(1)
                .deletions(0)
                .patch("@@ -1,1 +1,2 @@\n a\n+b")
                .build()
        };
        Ok(self.statuses.iter().map(entry).collect())
    }
}

#[async_trait]
impl PrFileSource for FakePr {
    async fn fetch_file(
        &self,
        _pr: &CanonicalPrId,
        path: &str,
        head_sha: &str,
    ) -> Result<Option<Vec<u8>>, PrDiffApiError> {
        self.file_fetches.fetch_add(1, Ordering::SeqCst);
        let head = self.head.lock().unwrap();
        assert_eq!(head.0, head_sha, "files are read at the pull request's head commit");
        Ok(head.1.get(path).cloned())
    }
}

fn session(event_id: &str, spawn_token: &str) -> PrFileReadSession {
    PrFileReadSession {
        event_id: event_id.into(),
        spawn_token: spawn_token.into(),
    }
}

/// Markdown of at least `bytes` bytes in which every line is different.
fn markdown(bytes: usize) -> String {
    let mut text = String::from("# Design\n\n");
    let mut line = 0;
    while text.len() < bytes {
        line += 1;
        text.push_str(&format!("{line}. The \"mirror\" step → copies `C:\\{line}`\tonce.\n"));
    }
    text
}

fn json_body_len(text: &str) -> usize {
    serde_json::to_string(text).unwrap().len() - 2
}

#[tokio::test]
async fn a_document_larger_than_one_output_is_read_completely_page_by_page() {
    let doc = markdown(120_000);
    let pr = FakePr::with_doc(&doc);
    let reader = pr.reader();
    let turn = session("gk_1", "tok");
    let view = reader.changed_files(PR_URL).await.unwrap();
    assert_eq!(reader.coverage(&turn, &view, DOC), ReadCoverage::Unread);

    let first = reader.read_page(&turn, PR_URL, Some(DOC), 1).await.unwrap();
    assert!(first.total_pages > 5, "{}", first.total_pages);
    assert_eq!(first.total_bytes, doc.len() as u64);
    assert_eq!(
        reader.coverage(&turn, &view, DOC),
        ReadCoverage::Partial {
            unread_pages: (2..=first.total_pages).collect(),
            total_pages: first.total_pages,
        }
    );

    let mut read = first.content;
    for page in 2..=first.total_pages {
        assert_ne!(reader.coverage(&turn, &view, DOC), ReadCoverage::Complete);
        let next = reader.read_page(&turn, PR_URL, Some(DOC), page).await.unwrap();
        assert!(json_body_len(&next.content) <= LIMIT);
        read.push_str(&next.content);
    }
    assert!(read == doc, "the pages must reproduce the document exactly");
    assert_eq!(reader.coverage(&turn, &view, DOC), ReadCoverage::Complete);
    assert_eq!(pr.file_fetches.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn reading_the_last_page_alone_is_a_partial_read() {
    let pr = FakePr::with_doc(&markdown(50_000));
    let reader = pr.reader();
    let turn = session("gk_1", "tok");
    let total = reader.read_page(&turn, PR_URL, Some(DOC), 1).await.unwrap().total_pages;
    let other = session("gk_1", "tok2");
    reader.read_page(&other, PR_URL, Some(DOC), total).await.unwrap();
    let view = reader.changed_files(PR_URL).await.unwrap();
    assert_eq!(
        reader.coverage(&other, &view, DOC),
        ReadCoverage::Partial {
            unread_pages: (1..total).collect(),
            total_pages: total,
        }
    );
}

#[tokio::test]
async fn a_read_counts_only_for_its_own_turn_and_head_commit() {
    let pr = FakePr::with_doc("short\n");
    let reader = pr.reader();
    let turn = session("gk_1", "tok");
    reader.read_page(&turn, PR_URL, Some(DOC), 1).await.unwrap();
    let view = reader.changed_files(PR_URL).await.unwrap();
    assert_eq!(reader.coverage(&turn, &view, DOC), ReadCoverage::Complete);
    for other in [session("gk_1", "tok2"), session("gk_2", "tok")] {
        assert_eq!(reader.coverage(&other, &view, DOC), ReadCoverage::Unread);
    }

    pr.push("head2", DOC, b"rewritten\n");
    let moved = reader.changed_files(PR_URL).await.unwrap();
    assert_eq!(moved.head_sha, "head2");
    assert_eq!(reader.coverage(&turn, &moved, DOC), ReadCoverage::Unread);
    let page = reader.read_page(&turn, PR_URL, Some(DOC), 1).await.unwrap();
    assert_eq!(
        (page.content.as_str(), page.head_sha.as_str()),
        ("rewritten\n", "head2")
    );
    assert_eq!(reader.coverage(&turn, &moved, DOC), ReadCoverage::Complete);
}

#[tokio::test]
async fn unreadable_files_are_errors_and_never_count_as_read() {
    let pr = FakePr::new(&[
        (DOC, "added"),
        ("docs/old.md", "removed"),
        ("docs/binary.md", "added"),
        ("docs/gone.md", "added"),
    ]);
    pr.push("head1", DOC, b"one page\n");
    pr.push("head1", "docs/binary.md", &[0xff, 0xfe, 0x00]);
    let reader = pr.reader();
    let turn = session("gk_1", "tok");
    let cases = [
        (
            "docs/old.md",
            1,
            PrFileError::Deleted {
                path: "docs/old.md".into(),
            },
        ),
        (
            "docs/binary.md",
            1,
            PrFileError::NotText {
                path: "docs/binary.md".into(),
            },
        ),
        (
            "docs/gone.md",
            1,
            PrFileError::MissingAtHead {
                path: "docs/gone.md".into(),
                head_sha: "head1".into(),
            },
        ),
        (
            "src/elsewhere.rs",
            1,
            PrFileError::NotInPullRequest {
                path: "src/elsewhere.rs".into(),
                pr_url: PR_URL.into(),
            },
        ),
        (
            DOC,
            0,
            PrFileError::PageOutOfRange {
                page: 0,
                total_pages: 1,
            },
        ),
        (
            DOC,
            2,
            PrFileError::PageOutOfRange {
                page: 2,
                total_pages: 1,
            },
        ),
    ];
    let view = reader.changed_files(PR_URL).await.unwrap();
    for (path, page, expected) in cases {
        let error = reader.read_page(&turn, PR_URL, Some(path), page).await.unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(reader.coverage(&turn, &view, path), ReadCoverage::Unread);
    }
}

#[tokio::test]
async fn omitting_the_path_lists_the_changed_files() {
    let pr = FakePr::new(&[(DOC, "added"), ("docs/old.md", "removed")]);
    let page = pr
        .reader()
        .read_page(&session("gk_1", "tok"), PR_URL, None, 1)
        .await
        .unwrap();
    assert_eq!(page.path, None);
    assert!(page.content.contains("added +1 -0 docs/design.md"), "{}", page.content);
    assert!(page.content.contains("deleted +1 -0 docs/old.md"), "{}", page.content);
}

#[test]
fn pages_fit_the_limit_and_reproduce_any_text() {
    let texts = [
        markdown(5_000),
        // No line break to split at, with one- to four-byte characters.
        "aé→🦀\"".repeat(400),
        // Escaped to six bytes each, and only line breaks.
        "\u{1}".repeat(300),
        "\n".repeat(700),
        // A line over the limit between two short ones.
        format!("short\n{}\nshort", "x".repeat(900)),
    ];
    for text in &texts {
        for limit in [6, 7, 64, 333] {
            let pages = split_pages(text, limit);
            assert!(pages.concat() == *text, "limit {limit}");
            for page in pages {
                assert!(
                    !page.is_empty() && json_body_len(page) <= limit,
                    "limit {limit}: {page:?}"
                );
            }
        }
    }
    assert_eq!(split_pages("", LIMIT), [""]);
    // A page ends at a line break when there is one to use.
    assert_eq!(split_pages("ab\ncd\nef", 9), ["ab\ncd\n", "ef"]);
}
