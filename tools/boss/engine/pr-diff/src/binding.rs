//! Bind removed-file entries to a head despite their merge-base Contents URLs.

use std::collections::HashMap;

use boss_github::trees::{PinnedTree, TreeApiErrorKind, fetch_pinned_tree_directory};

use super::*;

fn is_deleted_status(status: &str) -> bool {
    matches!(status, "removed" | "deleted")
}

fn classify_merge_base_error_message(message: &str) -> PrDiffApiError {
    if message.contains("returned no merge_base_commit.sha") {
        PrDiffApiError::new(PrDiffApiErrorKind::InvalidResponse, message.to_owned())
    } else {
        classify_stderr(message)
    }
}

/// GitHub points deletions at the merge base of `(base_sha, head_sha)`, unlike
/// other entries. Resolve that merge base when deletions are present, verify
/// each removed entry's ref against it, and prove absence at the immutable head
/// before marking these entries as head-bound. Walking directories avoids the
/// recursive tree API limit for large repositories.
pub(super) async fn bind_deletions(
    pr: &CanonicalPrId,
    revision: &PrComparisonRevision,
    files: &mut [PrFileInventoryEntry],
) -> Result<(), PrDiffApiError> {
    let repo_slug = format!("{}/{}", pr.owner, pr.repo);
    bind_deletions_with(
        revision,
        files,
        || async {
            boss_github::compare::fetch_merge_base(&repo_slug, &revision.base_sha, &revision.head_sha)
                .await
                .map_err(|err| {
                    if boss_github::is_github_paused(&err) {
                        PrDiffApiError::new(PrDiffApiErrorKind::Paused, boss_github::GITHUB_PAUSED_MESSAGE)
                    } else if err.chain().any(|cause| cause.is::<std::io::Error>()) {
                        PrDiffApiError::new(PrDiffApiErrorKind::Unreachable, err.to_string())
                    } else {
                        classify_merge_base_error_message(&err.to_string())
                    }
                })
        },
        |directory| async move {
            fetch_pinned_tree_directory(&pr.owner, &pr.repo, &revision.head_sha, &directory, |_| true)
                .await
                .map_err(|err| {
                    let kind = match err.kind {
                        TreeApiErrorKind::RateLimited => PrDiffApiErrorKind::RateLimited,
                        TreeApiErrorKind::NotAuthorized => PrDiffApiErrorKind::NotAuthorized,
                        TreeApiErrorKind::NotFound => PrDiffApiErrorKind::NotFound,
                        TreeApiErrorKind::Paused => PrDiffApiErrorKind::Paused,
                        TreeApiErrorKind::Unreachable => PrDiffApiErrorKind::Unreachable,
                    };
                    PrDiffApiError::new(kind, err.message)
                })
        },
    )
    .await
}

pub(super) async fn bind_deletions_with<M, MFut, F, Fut>(
    revision: &PrComparisonRevision,
    files: &mut [PrFileInventoryEntry],
    fetch_merge_base: M,
    fetch_directory: F,
) -> Result<(), PrDiffApiError>
where
    M: FnOnce() -> MFut,
    MFut: std::future::Future<Output = Result<String, PrDiffApiError>>,
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<PinnedTree, PrDiffApiError>>,
{
    if !files.iter().any(|file| is_deleted_status(&file.status)) {
        return Ok(());
    }
    let merge_base = fetch_merge_base().await?;
    let mut directories: HashMap<String, PinnedTree> = HashMap::new();
    for file in files {
        if !is_deleted_status(&file.status) {
            continue;
        }
        // A merge-base ref alone cannot bind a deletion to a head: two heads
        // sharing a merge base may delete different files.
        if file.contents_ref.as_deref() != Some(merge_base.as_str()) {
            file.contents_ref = None;
            continue;
        }
        let components: Vec<_> = file.filename.split('/').collect();
        let mut directory = String::new();
        let mut absent = false;
        for (index, component) in components.iter().enumerate() {
            if let std::collections::hash_map::Entry::Vacant(slot) = directories.entry(directory.clone()) {
                let tree = fetch_directory(directory.clone()).await?;
                if tree.truncated {
                    return Err(PrDiffApiError::new(
                        PrDiffApiErrorKind::InvalidResponse,
                        "Cannot verify deleted paths in a truncated directory tree",
                    ));
                }
                slot.insert(tree);
            }
            let tree = directories.get(&directory).expect("fetched directory");
            let Some(entry) = tree.entries.iter().find(|entry| entry.path == *component) else {
                absent = true;
                break;
            };
            if index + 1 == components.len() {
                absent = entry.object_type == "tree";
                break;
            }
            if entry.object_type != "tree" {
                absent = true;
                break;
            }
            if !directory.is_empty() {
                directory.push('/');
            }
            directory.push_str(component);
        }
        file.contents_ref = absent.then(|| revision.head_sha.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use boss_github::trees::PinnedTreeEntry;

    #[tokio::test]
    async fn merge_base_ref_does_not_bind_a_file_still_present_at_the_head() {
        let revision = PrComparisonRevision {
            base_sha: "base_tip".into(),
            head_sha: "head".into(),
            changed_files: 1,
        };
        let deleted = || {
            PrFileInventoryEntry::builder()
                .filename("file.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("merge_base")
                .build()
        };
        let mut files = vec![deleted()];
        bind_deletions_with(
            &revision,
            &mut files,
            || async { Ok("merge_base".into()) },
            |_| async {
                Ok(PinnedTree {
                    sha: "head".into(),
                    truncated: false,
                    entries: vec![PinnedTreeEntry {
                        path: "file.txt".into(),
                        object_sha: "blob".into(),
                        mode: "100644".into(),
                        object_type: "blob".into(),
                        size: None,
                    }],
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(files[0].contents_ref, None);

        let mut files = vec![deleted()];
        bind_deletions_with(
            &revision,
            &mut files,
            || async { Ok("merge_base".into()) },
            |_| async {
                Ok(PinnedTree {
                    sha: "head".into(),
                    truncated: false,
                    entries: vec![],
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(files[0].contents_ref.as_deref(), Some("head"));
    }

    #[tokio::test]
    async fn deleted_files_bind_against_merge_base_distinct_from_base_sha() {
        let revision = PrComparisonRevision {
            base_sha: "base_tip".into(),
            head_sha: "head".into(),
            changed_files: 3,
        };
        let merge_base_calls = AtomicUsize::new(0);
        let mut files = vec![
            PrFileInventoryEntry::builder()
                .filename("removed_a.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("merge_base")
                .build(),
            PrFileInventoryEntry::builder()
                .filename("stale_base_ref.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("base_tip")
                .build(),
            PrFileInventoryEntry::builder()
                .filename("modified.txt")
                .status("modified")
                .additions(1)
                .deletions(0)
                .contents_ref("head")
                .build(),
        ];

        bind_deletions_with(
            &revision,
            &mut files,
            || {
                merge_base_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok("merge_base".into()) }
            },
            |_| async {
                Ok(PinnedTree {
                    sha: "head".into(),
                    truncated: false,
                    entries: vec![],
                })
            },
        )
        .await
        .unwrap();

        assert_eq!(merge_base_calls.load(Ordering::SeqCst), 1);
        assert_eq!(files[0].contents_ref.as_deref(), Some("head"));
        assert_eq!(files[1].contents_ref, None);
        assert_eq!(files[2].contents_ref.as_deref(), Some("head"));
    }

    #[tokio::test]
    async fn no_deletions_skips_merge_base_and_tree_lookups() {
        let revision = PrComparisonRevision {
            base_sha: "base_tip".into(),
            head_sha: "head".into(),
            changed_files: 1,
        };
        let merge_base_calls = AtomicUsize::new(0);
        let tree_calls = AtomicUsize::new(0);
        let mut files = vec![
            PrFileInventoryEntry::builder()
                .filename("modified.txt")
                .status("modified")
                .additions(1)
                .deletions(0)
                .contents_ref("head")
                .build(),
        ];

        bind_deletions_with(
            &revision,
            &mut files,
            || {
                merge_base_calls.fetch_add(1, Ordering::SeqCst);
                async { Ok("merge_base".into()) }
            },
            |_| {
                tree_calls.fetch_add(1, Ordering::SeqCst);
                async {
                    Ok(PinnedTree {
                        sha: "head".into(),
                        truncated: false,
                        entries: vec![],
                    })
                }
            },
        )
        .await
        .unwrap();

        assert_eq!(merge_base_calls.load(Ordering::SeqCst), 0);
        assert_eq!(tree_calls.load(Ordering::SeqCst), 0);
        assert_eq!(files[0].contents_ref.as_deref(), Some("head"));
    }

    #[tokio::test]
    async fn truncated_tree_cannot_prove_a_deletion() {
        let revision = PrComparisonRevision {
            base_sha: "base_tip".into(),
            head_sha: "head".into(),
            changed_files: 1,
        };
        let mut files = vec![
            PrFileInventoryEntry::builder()
                .filename("file.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("merge_base")
                .build(),
        ];
        let err = bind_deletions_with(
            &revision,
            &mut files,
            || async { Ok("merge_base".into()) },
            |_| async {
                Ok(PinnedTree {
                    sha: "head".into(),
                    truncated: true,
                    entries: vec![],
                })
            },
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind, PrDiffApiErrorKind::InvalidResponse);
    }

    #[tokio::test]
    async fn merge_base_errors_preserve_classification() {
        let pr = CanonicalPrId::parse("https://github.com/spinyfin/mono/pull/4328").unwrap();
        let revision = PrComparisonRevision {
            base_sha: "base_tip".into(),
            head_sha: "head".into(),
            changed_files: 1,
        };
        let mut files = vec![
            PrFileInventoryEntry::builder()
                .filename("file.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("merge_base")
                .build(),
        ];

        let paused_err = boss_github::with_github_traffic_enabled_for_test(false, async {
            bind_deletions(&pr, &revision, &mut files).await
        })
        .await
        .unwrap_err();
        assert_eq!(paused_err.kind, PrDiffApiErrorKind::Paused);

        assert_eq!(
            classify_merge_base_error_message(
                "`gh api repos/o/r/compare/a...b` failed: API rate limit exceeded (HTTP 403)"
            )
            .kind,
            PrDiffApiErrorKind::RateLimited
        );
        assert_eq!(
            classify_merge_base_error_message("`gh api repos/o/r/compare/a...b` failed: Bad credentials (HTTP 401)")
                .kind,
            PrDiffApiErrorKind::NotAuthorized
        );
        assert_eq!(
            classify_merge_base_error_message("`gh api repos/o/r/compare/a...b` failed: Not Found (HTTP 404)").kind,
            PrDiffApiErrorKind::NotFound
        );
        assert_eq!(
            classify_merge_base_error_message("`gh api compare o/r a...b` returned no merge_base_commit.sha").kind,
            PrDiffApiErrorKind::InvalidResponse
        );
        assert_eq!(
            classify_merge_base_error_message("`gh api repos/o/r/compare/a...b` failed: connection reset by peer").kind,
            PrDiffApiErrorKind::Unreachable
        );
    }
}
