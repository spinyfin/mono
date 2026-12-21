use super::{error_from_probe_spawn, error_from_unsuccessful_probe, *};
use crate::work::{ConflictResolutionInsertInput, PendingMergeCheck, WorkDb, WorkItemPatch};
use boss_execution_contracts::NoopExecutionPublisher;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Real `gh` failure output, whatever the transport, is "no answer"; a
/// refusal is GitHub's answer.
#[test]
fn gh_output_with_no_answer_is_told_apart_from_a_refusal() {
    for unanswered in [
        "error connecting to api.github.com",
        "Post \"https://api.github.com/graphql\": dial tcp: lookup api.github.com: no such host",
        "error connecting to api.github.com: no such host",
        "dial tcp: lookup api.github.com: temporary failure in name resolution",
        "Post \"https://api.github.com/graphql\": net/http: TLS handshake timeout",
        "HTTP 502: Bad Gateway (https://api.github.com/graphql)",
        "HTTP 503: Service Unavailable",
        "GraphQL: API rate limit already exceeded for user ID 1",
    ] {
        assert!(is_transient_gh_failure(unanswered), "{unanswered}");
        assert!(
            matches!(merge_failure_from_gh_output(unanswered), MergeFailure::NotAnswered(_)),
            "{unanswered} must be NotAnswered"
        );
    }
    for answered in [
        "Pull request is not mergeable: the base branch policy prohibits the merge",
        "GraphQL: Head branch was modified. Review and try the merge again.",
        "Pull request #1 is closed",
    ] {
        assert!(!is_transient_gh_failure(answered), "{answered}");
        assert!(
            !matches!(merge_failure_from_gh_output(answered), MergeFailure::NotAnswered(_)),
            "{answered} must not be NotAnswered"
        );
    }
}

#[tokio::test]
async fn failing_probe_uses_typed_refusals_when_kill_switch_is_off() {
    with_merge_transient_retry_enabled(false, async {
        let spawn = error_from_probe_spawn("could not spawn gh");
        assert_eq!(
            spawn.downcast_ref::<MergeFailure>(),
            Some(&MergeFailure::ProbeUnavailable)
        );
        let stderr = error_from_unsuccessful_probe("API rate limit already exceeded".into()).await;
        assert_eq!(
            stderr.downcast_ref::<MergeFailure>(),
            Some(&MergeFailure::ProbeAccessDenied)
        );
    })
    .await;
}

#[tokio::test]
async fn failing_probe_is_unanswered_when_kill_switch_is_on() {
    with_merge_transient_retry_enabled(true, async {
        assert!(error_from_probe_spawn("could not spawn gh").is::<MergeNotAnswered>());
        assert!(
            error_from_unsuccessful_probe("API rate limit already exceeded".into())
                .await
                .is::<MergeNotAnswered>()
        );
    })
    .await;
}

struct ResumeExecutor {
    calls: AtomicUsize,
    disarms: AtomicUsize,
    fail: bool,
    fail_disarms: AtomicUsize,
}

impl ResumeExecutor {
    fn new(fail: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            disarms: AtomicUsize::new(0),
            fail,
            fail_disarms: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl DirectMergeExecutor for ResumeExecutor {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            anyhow::bail!("GitHub rejected the merge");
        }
        Ok(DirectMergeSuccess {
            head_sha: "resolved-head".into(),
        })
    }

    async fn execute_matching_head(&self, pr_url: &str, head: Option<&str>) -> Result<DirectMergeSuccess> {
        let mut success = self.execute(pr_url).await?;
        if let Some(head) = head {
            success.head_sha = head.into();
        }
        Ok(success)
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        self.disarms.fetch_add(1, Ordering::SeqCst);
        if self.fail_disarms.load(Ordering::SeqCst) > 0 {
            self.fail_disarms.fetch_sub(1, Ordering::SeqCst);
            anyhow::bail!("gh pr merge --disable-auto failed: boom");
        }
        Ok(())
    }
}

/// The (event, reason) pairs of the merge history, oldest first, and the
/// `detail` of each, read back from the ledger.
fn merge_history(db: &WorkDb, id: &str) -> Vec<(String, Option<String>, Option<String>)> {
    db.list_task_field_audit(id)
        .unwrap()
        .into_iter()
        .filter(|row| row.property == "merge_intent")
        .map(|row| {
            let event: serde_json::Value = serde_json::from_str(row.new_value.as_deref().unwrap()).unwrap();
            (event["event"].as_str().unwrap().to_owned(), row.reason_code, row.detail)
        })
        .collect()
}

fn position(history: &[(String, Option<String>, Option<String>)], event: &str) -> usize {
    history
        .iter()
        .position(|(name, ..)| name == event)
        .unwrap_or_else(|| panic!("no {event} in {history:?}"))
}

#[tokio::test]
async fn merge_resumes_once_only_after_the_requested_resolution_finishes() {
    for fail in [false, true] {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = boss_work_db::test_support::create_test_product_named(&db, "Merge continuation");
        let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
        let candidate = PendingMergeCheck {
            work_item_id: task.id.clone(),
            product_id: product.id.clone(),
            pr_url: "https://github.com/example/repo/pull/42".into(),
        };
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(candidate.pr_url.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        let executor = ResumeExecutor::new(fail);
        resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(
            executor.calls.load(Ordering::SeqCst),
            0,
            "readiness alone cannot authorize merging"
        );
        db.start_merge_conflict_resolution(&task.id, &candidate.pr_url, "main")
            .unwrap();
        db.mark_chore_blocked_merge_conflict(&task.id, &candidate.pr_url)
            .unwrap();
        let attempt = db
            .insert_conflict_resolution(
                ConflictResolutionInsertInput::builder()
                    .product_id(&product.id)
                    .work_item_id(&task.id)
                    .pr_url(&candidate.pr_url)
                    .pr_number(42)
                    .head_branch("feature")
                    .base_branch("main")
                    .base_sha_at_trigger("base")
                    .head_sha_before("old-head")
                    .build(),
            )
            .unwrap()
            .unwrap();
        resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(
            executor.calls.load(Ordering::SeqCst),
            0,
            "do not race the resolver's safety checks"
        );
        db.clear_chore_blocked_merge_conflict(&task.id, &candidate.pr_url)
            .unwrap();
        db.mark_conflict_resolution_succeeded_at_rung(&attempt.id, Some("resolved-head"), 1)
            .unwrap();
        db.park_work_item_as_actor(&task.id, true, Some("pause merge"), "human")
            .unwrap();
        resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(
            executor.calls.load(Ordering::SeqCst),
            0,
            "a parked request cannot resume"
        );
        db.park_work_item_as_actor(&task.id, false, None, "human").unwrap();
        resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(executor.calls.load(Ordering::SeqCst), 1);
        let card = db
            .get_work_tree(&product.id)
            .unwrap()
            .chores
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        let history = merge_history(&db, &task.id);
        let attempts: Vec<_> = history.iter().filter(|(name, ..)| name == "merge_attempted").collect();
        assert_eq!(attempts.len(), 1, "one command, one attempt record: {history:?}");
        assert_eq!(attempts[0].1.as_deref(), Some("conflict_resolved"));
        if fail {
            let failed = &history[position(&history, "attempt_failed")];
            assert_eq!(failed.1.as_deref(), Some("direct_merge_error"));
            assert!(failed.2.as_deref().unwrap().contains("GitHub rejected the merge"));
            assert!(position(&history, "merge_attempted") < position(&history, "attempt_failed"));
        } else {
            assert!(position(&history, "merge_attempted") < position(&history, "enqueued"));
        }
        if fail {
            assert_eq!(card.merge_queue_state, None);
            assert!(card.merge_queue_detail.unwrap().contains("GitHub rejected the merge"));
        } else {
            assert_eq!(card.merge_queue_state.as_deref(), Some("queued"));
            assert_eq!(
                db.get_active_github_merge_intent(&task.id, &candidate.pr_url)
                    .unwrap()
                    .unwrap()
                    .head_sha,
                "resolved-head"
            );
        }
    }
}

#[tokio::test]
async fn a_stopped_armed_merge_is_disarmed_on_github_once() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Disarm");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr_url = "https://github.com/example/repo/pull/42".to_owned();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(&pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url,
    };
    let executor = ResumeExecutor::new(false);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    assert_eq!(executor.disarms.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_confirmed_open_revision_does_not_stop_the_continuation() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Confirmed revision");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/example/repo/pull/42".into(),
    };
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(candidate.pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let revision = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, status = 'active' WHERE id = ?1",
            rusqlite::params![revision.id, task.id],
        )
        .unwrap();
    let request = db
        .remember_confirmed_merge_revisions(
            &task.id,
            &candidate.pr_url,
            &[boss_protocol::OpenMergeRevision {
                id: revision.id.clone(),
                label: "r1".into(),
                status: "active".into(),
                status_label: "doing".into(),
            }],
        )
        .unwrap();
    db.start_merge_conflict_resolution(&task.id, &candidate.pr_url, "main")
        .unwrap();
    assert!(
        db.attach_confirmed_merge_revisions(&task.id, &candidate.pr_url, &request)
            .unwrap()
    );
    db.mark_chore_blocked_merge_conflict(&task.id, &candidate.pr_url)
        .unwrap();
    let attempt = db
        .insert_conflict_resolution(
            ConflictResolutionInsertInput::builder()
                .product_id(&product.id)
                .work_item_id(&task.id)
                .pr_url(&candidate.pr_url)
                .pr_number(42)
                .head_branch("feature")
                .base_branch("main")
                .base_sha_at_trigger("base")
                .head_sha_before("old-head")
                .build(),
        )
        .unwrap()
        .unwrap();
    db.clear_chore_blocked_merge_conflict(&task.id, &candidate.pr_url)
        .unwrap();
    db.mark_conflict_resolution_succeeded_at_rung(&attempt.id, Some("resolved-head"), 1)
        .unwrap();
    let executor = ResumeExecutor::new(false);
    resume_after_conflict(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    assert_eq!(executor.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        db.get_active_github_merge_intent(&task.id, &candidate.pr_url)
            .unwrap()
            .unwrap()
            .head_sha,
        "resolved-head"
    );
}

struct StopDuringMerge<'a> {
    db: &'a WorkDb,
    id: &'a str,
}

#[async_trait]
impl DirectMergeExecutor for StopDuringMerge<'_> {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        self.db
            .stop_merge_conflict_resolution(self.id, "Stopped during merge")?;
        Ok(DirectMergeSuccess {
            head_sha: "resolved-head".into(),
        })
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn an_unrecorded_continuation_retries_disarm_after_a_failure() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Unrecorded");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/example/repo/pull/42".into(),
    };
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(candidate.pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.start_merge_conflict_resolution(&task.id, &candidate.pr_url, "main")
        .unwrap();
    resume_after_conflict(
        &db,
        &NoopExecutionPublisher,
        &candidate,
        &StopDuringMerge { db: &db, id: &task.id },
    )
    .await;
    assert!(
        db.merge_disarm_pending(&task.id, &candidate.pr_url).unwrap(),
        "the unrecorded GitHub merge must stay a durable disarm obligation"
    );
    let retry = ResumeExecutor::new(false);
    retry.fail_disarms.store(1, Ordering::SeqCst);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &retry).await;
    assert!(db.merge_disarm_pending(&task.id, &candidate.pr_url).unwrap());
    assert_eq!(retry.disarms.load(Ordering::SeqCst), 1);
    boss_engine_merge_poller::expire_merge_disarm_backoff(&candidate.work_item_id);
    let card = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|t| t.id == task.id)
        .unwrap();
    assert!(card.merge_queue_detail.as_deref().unwrap().contains("boom"));
    let history = merge_history(&db, &task.id);
    assert!(
        history.iter().any(|(event, _, detail)| event == "disarm_failed"
            && detail.as_deref().is_some_and(|text| text.contains("boom")))
    );
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &retry).await;
    assert!(!db.merge_disarm_pending(&task.id, &candidate.pr_url).unwrap());
    assert_eq!(retry.disarms.load(Ordering::SeqCst), 2);
}

/// Records a fresh merge request while the continuation's GitHub call is in
/// flight, after the earlier request was stopped.
struct FreshRequestDuringExecute<'a> {
    db: &'a WorkDb,
    id: &'a str,
    pr_url: &'a str,
}

#[async_trait]
impl DirectMergeExecutor for FreshRequestDuringExecute<'_> {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        self.db
            .stop_merge_conflict_resolution(self.id, "Stopped during merge")?;
        self.db.record_github_merge_intent(
            boss_work_db::GithubMergeIntentInsertInput::builder()
                .work_item_id(self.id)
                .pr_url(self.pr_url)
                .head_sha("fresh-head")
                .build(),
            "{}",
        )?;
        Ok(DirectMergeSuccess {
            head_sha: "resolved-head".into(),
        })
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        anyhow::bail!("disarm must not run for a newer request")
    }
}

#[tokio::test]
async fn a_newer_request_made_during_the_continuation_is_never_disarmed() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Newer request");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: "https://github.com/example/repo/pull/42".into(),
    };
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(candidate.pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.start_merge_conflict_resolution(&task.id, &candidate.pr_url, "main")
        .unwrap();
    resume_after_conflict(
        &db,
        &NoopExecutionPublisher,
        &candidate,
        &FreshRequestDuringExecute {
            db: &db,
            id: &task.id,
            pr_url: &candidate.pr_url,
        },
    )
    .await;
    assert_eq!(
        db.get_active_github_merge_intent(&task.id, &candidate.pr_url)
            .unwrap()
            .unwrap()
            .head_sha,
        "fresh-head",
        "the newer request keeps its active intent"
    );
    assert!(!db.merge_disarm_pending(&task.id, &candidate.pr_url).unwrap());
    assert!(db.list_pending_merge_disarms().unwrap().is_empty());
    let counting = ResumeExecutor::new(false);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &counting).await;
    assert_eq!(counting.disarms.load(Ordering::SeqCst), 0);
}

/// A fresh request lands while the disarm runs, then GitHub refuses to
/// turn auto-merge back on for it.
struct RearmFails<'a> {
    waiting: bool,
    db: &'a WorkDb,
    id: &'a str,
    pr_url: &'a str,
}

#[async_trait]
impl DirectMergeExecutor for RearmFails<'_> {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        if self.waiting {
            return Err(WaitingForChecks {
                head_sha: "fresh-head".into(),
            }
            .into());
        }
        anyhow::bail!("gh pr merge failed: not allowed")
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        self.db.record_github_merge_intent(
            boss_work_db::GithubMergeIntentInsertInput::builder()
                .work_item_id(self.id)
                .pr_url(self.pr_url)
                .head_sha("fresh-head")
                .build(),
            "{}",
        )?;
        Ok(())
    }
}

#[tokio::test]
async fn a_failed_rearm_after_a_disarm_retires_the_request_and_says_so() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Rearm");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr_url = "https://github.com/example/repo/pull/42".to_owned();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(&pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.clone(),
    };
    let executor = RearmFails {
        waiting: false,
        db: &db,
        id: &task.id,
        pr_url: &pr_url,
    };
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    assert!(db.get_active_github_merge_intent(&task.id, &pr_url).unwrap().is_none());
    assert!(!db.merge_disarm_pending(&task.id, &pr_url).unwrap());
    let card = db
        .get_work_tree(&product.id)
        .unwrap()
        .chores
        .into_iter()
        .find(|t| t.id == task.id)
        .unwrap();
    let history = merge_history(&db, &task.id);
    let attempted = position(&history, "merge_attempted");
    assert_eq!(history[attempted].1.as_deref(), Some("rearm_after_disarm_race"));
    let failed = &history[position(&history, "attempt_failed")];
    assert_eq!(failed.1.as_deref(), Some("direct_merge_error"));
    assert!(failed.2.as_deref().unwrap().contains("not allowed"));
    assert!(attempted < position(&history, "attempt_failed"));
    assert_eq!(card.merge_queue_state, None, "the card must not claim a queued merge");
    let detail = card.merge_queue_detail.unwrap();
    assert!(detail.contains("turn auto-merge back on"), "{detail}");
    assert!(!detail.contains("turn off auto-merge"), "{detail}");
}

/// A fresh request lands while the disarm runs and GitHub accepts the re-arm.
struct RearmSucceeds<'a>(RearmFails<'a>);

#[async_trait]
impl DirectMergeExecutor for RearmSucceeds<'_> {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        Ok(DirectMergeSuccess {
            head_sha: "fresh-head".into(),
        })
    }

    async fn disarm(&self, pr_url: &str) -> Result<()> {
        self.0.disarm(pr_url).await
    }
}

#[tokio::test]
async fn a_successful_rearm_after_a_disarm_is_recorded_as_an_attempt_and_its_outcome() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Rearm ok");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr_url = "https://github.com/example/repo/pull/42".to_owned();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(&pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.clone(),
    };
    let executor = RearmSucceeds(RearmFails {
        waiting: false,
        db: &db,
        id: &task.id,
        pr_url: &pr_url,
    });
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    let history = merge_history(&db, &task.id);
    let attempted = position(&history, "merge_attempted");
    assert_eq!(history[attempted].1.as_deref(), Some("rearm_after_disarm_race"));
    let enqueued = history
        .iter()
        .rposition(|(name, reason, _)| name == "enqueued" && reason.as_deref() == Some("rearm_after_disarm_race"))
        .unwrap_or_else(|| panic!("no rearm outcome in {history:?}"));
    assert!(attempted < enqueued);
    assert!(history.iter().all(|(name, ..)| name != "attempt_failed"), "{history:?}");
}

#[tokio::test]
async fn auto_merge_that_is_already_off_completes_the_disarm() {
    struct AlreadyOff;
    #[async_trait]
    impl DirectMergeExecutor for AlreadyOff {
        async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
            anyhow::bail!("unused")
        }
        async fn disarm(&self, _: &str) -> Result<()> {
            anyhow::bail!("gh pr merge --disable-auto failed: any wording at all")
        }
        async fn auto_merge_enabled(&self, _: &str) -> Result<bool> {
            Ok(false)
        }
    }
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Already off");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr_url = "https://github.com/example/repo/pull/42".to_owned();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(&pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.clone(),
    };
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &AlreadyOff).await;
    assert!(db.list_pending_merge_disarms().unwrap().is_empty());
}

struct RateLimitedDisarm {
    disarms: AtomicUsize,
}

#[async_trait]
impl DirectMergeExecutor for RateLimitedDisarm {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        anyhow::bail!("unused")
    }
    async fn disarm(&self, _: &str) -> Result<()> {
        self.disarms.fetch_add(1, Ordering::SeqCst);
        anyhow::bail!("GraphQL: API rate limit already exceeded for user ID 1")
    }
}

#[tokio::test]
async fn a_rate_limited_disarm_does_not_retry_until_backoff_ends() {
    boss_engine_merge_poller::with_isolated_merge_disarm_cooldown(async {
        let (db, _, candidate) = pending_disarm_fixture();
        let executor = RateLimitedDisarm {
            disarms: AtomicUsize::new(0),
        };
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(executor.disarms.load(Ordering::SeqCst), 1);
        assert!(
            db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)
                .unwrap()
        );
        boss_engine_merge_poller::expire_merge_disarm_cooldown();
        boss_engine_merge_poller::expire_merge_disarm_backoff(&candidate.work_item_id);
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(executor.disarms.load(Ordering::SeqCst), 2);
    })
    .await;
}

#[tokio::test]
async fn a_failed_disarm_does_not_delay_another_prs_withdrawal() {
    let (db, product_id, cooling) = pending_disarm_fixture();
    let other_task = boss_work_db::test_support::create_test_chore_manual(&db, product_id, "Other");
    let other_url = "https://github.com/example/repo/pull/43".to_owned();
    db.update_work_item(
        &other_task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(other_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&other_task.id)
            .pr_url(&other_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&other_task.id, &other_url)
        .unwrap();
    db.stop_merge_conflict_resolution(&other_task.id, "manual_abandon")
        .unwrap();
    let ready = PendingMergeCheck {
        work_item_id: other_task.id.clone(),
        product_id: cooling.product_id.clone(),
        pr_url: other_url,
    };
    // A PR-specific (non-rate-limit) failure backs off only that PR; another PR
    // still withdraws immediately.
    let failing = ResumeExecutor::new(false);
    failing.fail_disarms.store(1, Ordering::SeqCst);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &cooling, &failing).await;
    assert_eq!(failing.disarms.load(Ordering::SeqCst), 1);
    let ready_executor = ResumeExecutor::new(false);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &ready, &ready_executor).await;
    assert_eq!(ready_executor.disarms.load(Ordering::SeqCst), 1);
    assert!(!db.merge_disarm_pending(&ready.work_item_id, &ready.pr_url).unwrap());
    assert!(db.merge_disarm_pending(&cooling.work_item_id, &cooling.pr_url).unwrap());
}

#[tokio::test]
async fn a_rate_limited_disarm_pauses_other_prs_until_cooldown_ends() {
    boss_engine_merge_poller::with_isolated_merge_disarm_cooldown(async {
        let (db, product_id, limited_item) = pending_disarm_fixture();
        let other_task = boss_work_db::test_support::create_test_chore_manual(&db, product_id, "Other");
        let other_url = "https://github.com/example/repo/pull/44".to_owned();
        db.update_work_item(
            &other_task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(other_url.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        db.record_github_merge_intent(
            boss_work_db::GithubMergeIntentInsertInput::builder()
                .work_item_id(&other_task.id)
                .pr_url(&other_url)
                .head_sha("head")
                .build(),
            "{}",
        )
        .unwrap();
        db.mark_chore_blocked_merge_conflict(&other_task.id, &other_url)
            .unwrap();
        db.stop_merge_conflict_resolution(&other_task.id, "manual_abandon")
            .unwrap();
        let other = PendingMergeCheck {
            work_item_id: other_task.id.clone(),
            product_id: limited_item.product_id.clone(),
            pr_url: other_url,
        };
        let limited = RateLimitedDisarm {
            disarms: AtomicUsize::new(0),
        };
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &limited_item, &limited).await;
        assert_eq!(limited.disarms.load(Ordering::SeqCst), 1);

        let other_executor = ResumeExecutor::new(false);
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &other, &other_executor).await;
        assert_eq!(
            other_executor.disarms.load(Ordering::SeqCst),
            0,
            "account-wide rate limit pauses withdrawals on other PRs too"
        );
        assert!(db.merge_disarm_pending(&other.work_item_id, &other.pr_url).unwrap());

        boss_engine_merge_poller::expire_merge_disarm_cooldown();
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &other, &other_executor).await;
        assert_eq!(other_executor.disarms.load(Ordering::SeqCst), 1);
        assert!(!db.merge_disarm_pending(&other.work_item_id, &other.pr_url).unwrap());
    })
    .await;
}

fn pending_disarm_fixture() -> (WorkDb, String, PendingMergeCheck) {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Disarm");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr_url = "https://github.com/example/repo/pull/42".to_owned();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(&pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id,
        product_id: product.id.clone(),
        pr_url,
    };
    (db, product.id, candidate)
}

#[tokio::test]
async fn identical_disarm_failures_do_not_grow_the_history() {
    let (db, _, candidate) = pending_disarm_fixture();
    let retry = ResumeExecutor::new(false);
    retry.fail_disarms.store(3, Ordering::SeqCst);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &retry).await;
    boss_engine_merge_poller::expire_merge_disarm_backoff(&candidate.work_item_id);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &retry).await;
    assert_eq!(retry.disarms.load(Ordering::SeqCst), 2);
    assert!(
        db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
    );
    let failed = merge_history(&db, &candidate.work_item_id)
        .into_iter()
        .filter(|(event, ..)| event == "disarm_failed")
        .count();
    assert_eq!(failed, 1);
}

#[tokio::test]
async fn delayed_github_materialization_waits_for_a_later_sweep() {
    struct Delayed {
        attempts: AtomicUsize,
    }
    #[async_trait]
    impl DirectMergeExecutor for Delayed {
        async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
            anyhow::bail!("unused")
        }
        async fn disarm(&self, _: &str) -> Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            Err(super::disarm::MergeStateStillMaterializing.into())
        }
    }
    let (db, _, candidate) = pending_disarm_fixture();
    let executor = Delayed {
        attempts: AtomicUsize::new(0),
    };
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    assert!(
        db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
    );
    assert_eq!(executor.attempts.load(Ordering::SeqCst), 1);
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    assert!(
        !db.merge_disarm_pending(&candidate.work_item_id, &candidate.pr_url)
            .unwrap()
    );
    assert_eq!(executor.attempts.load(Ordering::SeqCst), 2);
}

/// While the older request's re-arm runs, that request is retired and a
/// newer one becomes active; the older call then fails.
struct RearmFailsAfterReplacement<'a> {
    waiting: bool,
    db: &'a WorkDb,
    id: &'a str,
    pr_url: &'a str,
}

#[async_trait]
impl DirectMergeExecutor for RearmFailsAfterReplacement<'_> {
    async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
        self.db
            .retire_github_merge_intent(self.id, self.pr_url, "head_advanced")?;
        self.db.record_github_merge_intent(
            boss_work_db::GithubMergeIntentInsertInput::builder()
                .work_item_id(self.id)
                .pr_url(self.pr_url)
                .head_sha("newest-head")
                .build(),
            "{}",
        )?;
        if self.waiting {
            return Err(WaitingForChecks {
                head_sha: "fresh-head".into(),
            }
            .into());
        }
        anyhow::bail!("gh pr merge failed: late error")
    }

    async fn disarm(&self, _: &str) -> Result<()> {
        self.db.record_github_merge_intent(
            boss_work_db::GithubMergeIntentInsertInput::builder()
                .work_item_id(self.id)
                .pr_url(self.pr_url)
                .head_sha("fresh-head")
                .build(),
            "{}",
        )?;
        Ok(())
    }
}

#[tokio::test]
async fn a_late_rearm_failure_does_not_retire_a_newer_successful_request() {
    for waiting in [false, true] {
        let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
        let product = boss_work_db::test_support::create_test_product_named(&db, "Late rearm");
        let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
        let pr_url = "https://github.com/example/repo/pull/42".to_owned();
        db.update_work_item(
            &task.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some(pr_url.clone()),
                ..Default::default()
            },
        )
        .unwrap();
        db.record_github_merge_intent(
            boss_work_db::GithubMergeIntentInsertInput::builder()
                .work_item_id(&task.id)
                .pr_url(&pr_url)
                .head_sha("head")
                .build(),
            "{}",
        )
        .unwrap();
        db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
        db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
        let candidate = PendingMergeCheck {
            work_item_id: task.id.clone(),
            product_id: product.id.clone(),
            pr_url: pr_url.clone(),
        };
        let executor = RearmFailsAfterReplacement {
            waiting,
            db: &db,
            id: &task.id,
            pr_url: &pr_url,
        };
        disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
        assert_eq!(
            db.get_active_github_merge_intent(&task.id, &pr_url)
                .unwrap()
                .unwrap()
                .head_sha,
            "newest-head",
            "the newer request keeps its active intent"
        );
        let card = db
            .get_work_tree(&product.id)
            .unwrap()
            .chores
            .into_iter()
            .find(|t| t.id == task.id)
            .unwrap();
        assert_eq!(card.merge_queue_state.as_deref(), Some("queued"));
    }
}

// --- MergeAction::as_str ---

#[test]
fn merge_action_requested_as_str() {
    assert_eq!(MergeAction::Requested.as_str(), "merge_requested");
}

#[test]
fn merge_action_trunk_enqueued_as_str() {
    assert_eq!(MergeAction::TrunkEnqueued.as_str(), "trunk_enqueued");
    assert_eq!(MergeAction::RebasingOntoBase.as_str(), "rebasing_onto_base");
}

#[test]
fn merge_action_trunk_already_enqueued_as_str() {
    assert_eq!(MergeAction::TrunkAlreadyEnqueued.as_str(), "trunk_already_enqueued");
}

#[tokio::test]
async fn a_waiting_rearm_preserves_the_new_request() {
    let db = boss_work_db::test_support::open_with_cached_schema(std::path::PathBuf::from(":memory:")).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Rearm");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr_url = "https://github.com/example/repo/pull/42".to_owned();
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr_url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(&pr_url)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, &pr_url).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id.clone(),
        product_id: product.id.clone(),
        pr_url: pr_url.clone(),
    };
    let executor = RearmFails {
        waiting: true,
        db: &db,
        id: &task.id,
        pr_url: &pr_url,
    };
    disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor).await;
    assert!(!db.merge_disarm_pending(&task.id, &pr_url).unwrap());
    let intent = db.active_merge_intent(&task.id, &pr_url).unwrap().unwrap();
    assert_eq!(intent.reason.as_deref(), Some("waiting_for_checks"));
    assert_eq!(intent.approved_head_sha.as_deref(), Some("fresh-head"));
    assert_eq!(intent.detail.as_deref(), Some("Will merge when checks pass"));
    assert!(db.get_active_github_merge_intent(&task.id, &pr_url).unwrap().is_none());
    let executor = ResumeExecutor::new(false);
    let probe = boss_observation_contracts::PrLifecycleProbe::builder()
        .url(&pr_url)
        .state(boss_observation_contracts::PrLifecycleState::Open(
            boss_observation_contracts::OpenPrStatus::clean(),
        ))
        .head_ref_oid("fresh-head")
        .labels(vec![])
        .review(boss_observation_contracts::PrReviewState::Unknown)
        .raw_merge_state_status("CLEAN")
        .build();
    resume_waiting_merge(&db, &NoopExecutionPublisher, &candidate, &probe, &executor).await;
    assert_eq!(executor.calls.load(Ordering::SeqCst), 1);
    assert!(db.get_active_github_merge_intent(&task.id, &pr_url).unwrap().is_some());
}

#[tokio::test]
async fn overlapping_disarm_callers_recheck_the_obligation_after_serializing() {
    struct BlockedDisarm {
        entered: tokio::sync::Notify,
        release: tokio::sync::Notify,
        calls: AtomicUsize,
    }
    #[async_trait::async_trait]
    impl DirectMergeExecutor for BlockedDisarm {
        async fn execute(&self, _: &str) -> Result<DirectMergeSuccess> {
            panic!("no rearm expected")
        }
        async fn disarm(&self, _: &str) -> Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }
    let db = boss_work_db::test_support::open_with_cached_schema(":memory:".into()).unwrap();
    let product = boss_work_db::test_support::create_test_product_named(&db, "Concurrent disarm");
    let task = boss_work_db::test_support::create_test_chore_manual(&db, product.id.clone(), "Merge");
    let pr = "https://github.com/example/disarm/pull/71";
    db.update_work_item(
        &task.id,
        WorkItemPatch {
            status: Some("in_review".into()),
            pr_url: Some(pr.into()),
            ..Default::default()
        },
    )
    .unwrap();
    db.record_github_merge_intent(
        boss_work_db::GithubMergeIntentInsertInput::builder()
            .work_item_id(&task.id)
            .pr_url(pr)
            .head_sha("head")
            .build(),
        "{}",
    )
    .unwrap();
    db.mark_chore_blocked_merge_conflict(&task.id, pr).unwrap();
    db.stop_merge_conflict_resolution(&task.id, "manual_abandon").unwrap();
    let candidate = PendingMergeCheck {
        work_item_id: task.id,
        product_id: product.id,
        pr_url: pr.into(),
    };
    let executor = BlockedDisarm {
        entered: Default::default(),
        release: Default::default(),
        calls: AtomicUsize::new(0),
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor),
            async {
                executor.entered.notified().await;
                let second = disarm_stopped_merge(&db, &NoopExecutionPublisher, &candidate, &executor);
                tokio::pin!(second);
                std::future::poll_fn(|cx| {
                    assert!(second.as_mut().poll(cx).is_pending());
                    std::task::Poll::Ready(())
                })
                .await;
                assert_eq!(executor.calls.load(Ordering::SeqCst), 1);
                executor.release.notify_one();
                second.await;
            }
        );
    })
    .await
    .expect("overlapping disarms finish");
    assert_eq!(executor.calls.load(Ordering::SeqCst), 1);
    assert!(!db.merge_disarm_pending(&candidate.work_item_id, pr).unwrap());
}
