//! Bind removed-file entries to a head despite their base-side Contents URLs.

use std::collections::HashMap;

use boss_github::trees::{PinnedTree, TreeApiErrorKind, fetch_pinned_tree_directory};

use super::*;

/// GitHub points deletions at the base, unlike other entries. Prove absence
/// at the immutable head before marking these entries as head-bound. Walking
/// directories avoids the recursive tree API limit for large repositories.
pub(super) async fn bind_deletions(
    pr: &CanonicalPrId,
    revision: &PrComparisonRevision,
    files: &mut [PrFileInventoryEntry],
) -> Result<(), PrDiffApiError> {
    bind_deletions_with(revision, files, |directory| async move {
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
    })
    .await
}

async fn bind_deletions_with<F, Fut>(
    revision: &PrComparisonRevision,
    files: &mut [PrFileInventoryEntry],
    fetch_directory: F,
) -> Result<(), PrDiffApiError>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = Result<PinnedTree, PrDiffApiError>>,
{
    let mut directories: HashMap<String, PinnedTree> = HashMap::new();
    for file in files {
        if !matches!(file.status.as_str(), "removed" | "deleted") {
            continue;
        }
        // A base-side ref alone cannot bind a deletion to a head: two heads
        // based on the same commit may delete different files.
        if file.contents_ref.as_deref() != Some(revision.base_sha.as_str()) {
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
    use super::*;
    use boss_github::trees::PinnedTreeEntry;

    #[tokio::test]
    async fn base_ref_does_not_bind_a_file_still_present_at_the_head() {
        let revision = PrComparisonRevision {
            base_sha: "base".into(),
            head_sha: "head".into(),
            changed_files: 1,
        };
        let deleted = || {
            PrFileInventoryEntry::builder()
                .filename("file.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("base")
                .build()
        };
        let mut files = vec![deleted()];
        bind_deletions_with(&revision, &mut files, |_| async {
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
        })
        .await
        .unwrap();
        assert_eq!(files[0].contents_ref, None);
        let mut files = vec![deleted()];
        bind_deletions_with(&revision, &mut files, |_| async {
            Ok(PinnedTree {
                sha: "head".into(),
                truncated: false,
                entries: vec![],
            })
        })
        .await
        .unwrap();
        assert_eq!(files[0].contents_ref.as_deref(), Some("head"));
    }

    #[tokio::test]
    async fn truncated_tree_cannot_prove_a_deletion() {
        let revision = PrComparisonRevision {
            base_sha: "base".into(),
            head_sha: "head".into(),
            changed_files: 1,
        };
        let mut files = vec![
            PrFileInventoryEntry::builder()
                .filename("file.txt")
                .status("removed")
                .additions(0)
                .deletions(1)
                .contents_ref("base")
                .build(),
        ];
        let err = bind_deletions_with(&revision, &mut files, |_| async {
            Ok(PinnedTree {
                sha: "head".into(),
                truncated: true,
                entries: vec![],
            })
        })
        .await
        .unwrap_err();
        assert_eq!(err.kind, PrDiffApiErrorKind::InvalidResponse);
    }
}
