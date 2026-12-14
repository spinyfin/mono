use super::tests::{FakeSource, PR_URL, SAMPLE_PATCH, sample_file, sample_meta};
use super::*;

#[tokio::test]
async fn force_push_away_and_back_does_not_cache_intermediate_patches() {
    let source = FakeSource::new(
        sample_meta("base1", "head1", 1),
        vec![sample_file("correct.rs", Some(SAMPLE_PATCH), 2, 1)],
    );
    let mut intermediate = sample_file("wrong.rs", Some(SAMPLE_PATCH), 2, 1);
    intermediate.contents_ref = Some("head2".to_owned());
    source.push_files(Ok(vec![intermediate]));
    let service = PrDiffService::with_source(source.clone());
    let diff = service.get_pr_diff(PR_URL, false).await.unwrap();
    assert_eq!(diff.head_sha, "head1");
    assert_eq!(diff.files[0].path, "correct.rs");
    assert_eq!(source.files_calls(), 2);
    assert_eq!(service.get_pr_diff(PR_URL, false).await.unwrap(), diff);
    assert_eq!(source.files_calls(), 2);
}

#[test]
fn patchless_zero_count_changes_do_not_claim_a_content_type() {
    for (path, status) in [
        ("renamed.png", "renamed"),
        ("empty.txt", "added"),
        ("script.sh", "modified"),
    ] {
        let file = PrFileInventoryEntry::builder()
            .filename(path)
            .status(status)
            .additions(0)
            .deletions(0)
            .build();
        let converted = convert_file_entry(file, DEFAULT_MAX_PATCH_BYTES);
        assert_eq!(converted.patch, None);
        assert_eq!(converted.omission_reason, Some(PrDiffPatchOmissionReason::NoTextPatch));
    }
}

#[tokio::test]
async fn timestamps_are_iso8601_utc_for_empty_and_populated_diffs() {
    for files in [vec![], vec![sample_file("a.rs", Some(SAMPLE_PATCH), 2, 1)]] {
        let source = FakeSource::new(sample_meta("base1", "head1", files.len() as u64), files);
        let diff = PrDiffService::with_source(source)
            .get_pr_diff(PR_URL, false)
            .await
            .unwrap();
        assert!(boss_engine_utils::iso8601::parse_iso8601_to_epoch(&diff.fetched_at).is_some());
    }
}

#[test]
fn shared_transport_errors_preserve_classification() {
    assert_eq!(
        classify_fetch_error(PrFetchError::Io(boss_github::github_paused_io_error())).kind,
        PrDiffApiErrorKind::Paused
    );
    assert_eq!(
        classify_fetch_error(PrFetchError::Stderr("API rate limit exceeded (HTTP 403)".into())).kind,
        PrDiffApiErrorKind::RateLimited
    );
    assert_eq!(
        classify_fetch_error(PrFetchError::InvalidResponse("invalid JSON".into())).kind,
        PrDiffApiErrorKind::InvalidResponse
    );
}
