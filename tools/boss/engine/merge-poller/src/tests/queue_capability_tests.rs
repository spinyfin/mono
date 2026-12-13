use super::*;
use std::os::unix::process::ExitStatusExt;

#[tokio::test]
async fn capability_caches_both_answers_by_repo_and_branch_and_expires() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_for_runner = calls.clone();
    let mut command = CommandMergeProbe::new();
    command.test_runner = Some(Arc::new(move |args| {
        calls_for_runner.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let enabled = args.iter().any(|arg| arg == "branch=main");
            Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: serde_json::json!({"data":{"repository":{"mergeQueue":
                    if enabled { serde_json::json!({"id":"MQ_enabled"}) } else { serde_json::Value::Null }
                }}})
                .to_string()
                .into_bytes(),
                stderr: vec![],
            })
        })
    }));
    let mut probe = probe_with_queue_fields(false, None, None, None, true, None);
    for (repo, branch, expected) in [
        ("foo/bar", "main", true),
        ("foo/bar", "release/v2", false),
        ("other/repo", "main", true),
    ] {
        probe.url = format!("https://github.com/{repo}/pull/1");
        probe.base_ref_name = Some(branch.to_owned());
        assert_eq!(command.github_merge_queue_available(&probe).await, Some(expected));
        // A different PR on the same base shares the capability cache.
        probe.url = format!("https://github.com/{repo}/pull/2");
        assert_eq!(command.github_merge_queue_available(&probe).await, Some(expected));
    }
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    command
        .merge_queue_cache
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|(_, at)| {
            *at = std::time::Instant::now() - std::time::Duration::from_secs(301);
        });
    assert_eq!(command.github_merge_queue_available(&probe).await, Some(true));
    assert_eq!(calls.load(Ordering::SeqCst), 4);
}

#[test]
fn capability_errors_are_unknown_instead_of_negative() {
    use crate::queue_capability::parse_capability;
    assert_eq!(
        parse_capability(
            &serde_json::json!({"errors":[{"message":"unavailable"}],"data":{"repository":{"mergeQueue":null}}})
        ),
        None
    );
    assert_eq!(parse_capability(&serde_json::json!({"data":{"repository":null}})), None);
    assert_eq!(parse_capability(&serde_json::json!({"data":{"repository":{}}})), None);
}

#[tokio::test]
async fn queue_membership_corrects_cached_negative_without_a_lookup() {
    let command = CommandMergeProbe::new();
    let mut probe = probe_with_queue_fields(true, None, None, None, false, None);
    probe.base_ref_name = Some("main".to_owned());
    command.merge_queue_cache.lock().unwrap().insert(
        ("foo".to_owned(), "bar".to_owned(), "main".to_owned()),
        (false, std::time::Instant::now()),
    );
    assert_eq!(command.github_merge_queue_available(&probe).await, Some(true));
}

#[test]
fn auto_merge_url_requires_queue_capability() {
    let mut probe = probe_with_queue_fields(false, None, None, None, true, None);
    probe.base_ref_name = Some("release/v2".to_owned());
    for available in [Some(true), Some(false), None] {
        probe.github_merge_queue_available = available;
        let detail: serde_json::Value = serde_json::from_str(&merge_queue_detail_json(&probe).unwrap()).unwrap();
        assert_eq!(
            detail["queue_url"].as_str(),
            if available == Some(true) {
                Some("https://github.com/foo/bar/queue/release/v2")
            } else {
                None
            }
        );
    }
}

#[tokio::test]
async fn waiting_merge_link_tracks_capability_and_clears_legacy_url() {
    let (_dir, db) = open_db();
    let product = create_test_product_with_repo(&db, "Queue capability", Some("git@github.com:foo/bar.git"));
    let pr_url = "https://github.com/foo/bar/pull/1";
    let task = chore_in_review_for_product(&db, &product.id, "Merge requested", pr_url);
    db.record_waiting_merge_intent(&task, pr_url, "head-1").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.to_owned(),
    };
    let publisher = RecordingPublisher::default();
    let mut probe = probe_with_queue_fields(false, None, None, None, false, None);
    probe.head_ref_oid = Some("head-1".to_owned());
    probe.base_ref_name = Some("main".to_owned());
    for available in [true, false, true] {
        probe.github_merge_queue_available = Some(available);
        update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
        let (_, detail) = merge_queue_columns(&db, &task);
        assert_eq!(
            detail["queue_url"].as_str(),
            available.then_some("https://github.com/foo/bar/queue/main")
        );
    }
    // An optimistic accepted merge can preserve queue membership while the
    // next observation corrects the legacy, unverified URL.
    db.record_github_merge_intent(
        crate::work::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task)
            .pr_url(pr_url)
            .head_sha("head-1")
            .build(),
        r#"{"source":"github","queue_url":"https://github.com/foo/bar/queue/main"}"#,
    )
    .unwrap();
    probe.github_merge_queue_available = Some(false);
    update_pr_poll_state(&db, &publisher, &candidate, &probe, None, "test").await;
    let (state, detail) = merge_queue_columns(&db, &task);
    assert_eq!(state.as_deref(), Some("queued"));
    assert!(detail["queue_url"].is_null());
}

#[tokio::test]
async fn cold_cache_failure_backs_off_across_batch_and_requests_rate_limit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let should_fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let saw_rate_limit_selection = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let calls_ref = calls.clone();
    let fail_ref = should_fail.clone();
    let rl_ref = saw_rate_limit_selection.clone();

    let mut command = CommandMergeProbe::new();
    command.test_runner = Some(Arc::new(move |args| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        if args.iter().any(|a| a.contains("rateLimit")) {
            rl_ref.store(true, Ordering::SeqCst);
        }
        let failing = fail_ref.load(Ordering::SeqCst);
        Box::pin(async move {
            if failing {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(1 << 8),
                    stdout: serde_json::json!({
                        "errors": [{ "message": "Repository unavailable" }]
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: b"gh: Repository unavailable\n".to_vec(),
                })
            } else {
                Ok(std::process::Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: serde_json::json!({
                        "data": {
                            "rateLimit": { "cost": 1, "limit": 5000, "remaining": 4999, "used": 1, "resetAt": "2026-12-13T22:00:00Z" },
                            "repository": { "mergeQueue": { "id": "MQ_main" } }
                        }
                    })
                    .to_string()
                    .into_bytes(),
                    stderr: Vec::new(),
                })
            }
        })
    }));

    // 25 open PRs on the same cold (uncached) `(owner, repo, branch)` must attempt
    // the failing GraphQL query once, then suppress the remaining 24 in the chunk.
    for idx in 1..=25 {
        let mut pr_probe = probe_with_queue_fields(false, None, None, None, false, None);
        pr_probe.url = format!("https://github.com/foo/bar/pull/{idx}");
        pr_probe.base_ref_name = Some("main".to_owned());
        assert_eq!(command.github_merge_queue_available(&pr_probe).await, None);
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "cold-cache failure must back off instead of retrying 25 times per chunk"
    );
    assert!(
        saw_rate_limit_selection.load(Ordering::SeqCst),
        "capability query must select rateLimit for quota attribution"
    );

    // Once the backoff expires and GitHub recovers, the capability caches normally.
    should_fail.store(false, Ordering::SeqCst);
    command
        .merge_queue_failure_backoff
        .lock()
        .unwrap()
        .values_mut()
        .for_each(|(until, _)| *until = std::time::Instant::now() - std::time::Duration::from_secs(1));
    let mut pr_probe = probe_with_queue_fields(false, None, None, None, false, None);
    pr_probe.url = "https://github.com/foo/bar/pull/1".to_owned();
    pr_probe.base_ref_name = Some("main".to_owned());
    assert_eq!(command.github_merge_queue_available(&pr_probe).await, Some(true));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(command.merge_queue_failure_backoff.lock().unwrap().is_empty());
}
