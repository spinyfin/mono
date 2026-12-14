use super::*;
use boss_engine_runtime::test_support::{create_active_chore, create_product, source_capture_packet};
use boss_work_db::{PrSourceCaptureTrigger, PublishReviewGuideOutcome};
use std::sync::atomic::{AtomicUsize, Ordering};

const PR_URL: &str = "https://github.com/acme/widget/pull/91";
const REPORTED_EVIDENCE: &str = "`bazel test //widget:layout_test` passed (12 tests).";

struct Fixture {
    state: Arc<ServerState>,
    _dir: tempfile::TempDir,
    root: String,
    calls: Arc<AtomicUsize>,
}

impl Fixture {
    fn new(fail_capture: bool) -> Self {
        Self::build(fail_capture, false, false)
    }

    fn with_scheduler_wakeups() -> Self {
        Self::build(false, true, false)
    }

    fn with_markdown_files() -> Self {
        Self::build(false, false, true)
    }

    fn build(fail_capture: bool, enable_dispatch_ready_bus: bool, markdown: bool) -> Self {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let mut packet = source_capture_packet(PR_URL, "base", "head");
        packet.body = Some(format!("## Validation\n\n{REPORTED_EVIDENCE}"));
        if markdown {
            packet.files.push(
                boss_pr_review_sources::SourceFile::builder()
                    .path("docs/design.md")
                    .change_kind(boss_pr_review_sources::ChangeKind::Modified)
                    .additions(1)
                    .deletions(0)
                    .build(),
            );
        }
        let output = packet.clone();
        let collect: boss_engine_completion::review_guide_capture::PacketCollectFn =
            Arc::new(move |url, observed, branch, _| {
                assert_eq!(url, PR_URL);
                assert!(observed.is_none());
                assert!(branch.is_none(), "manual capture must not require a live head branch");
                count.fetch_add(1, Ordering::SeqCst);
                let packet = output.clone();
                Box::pin(async move {
                    anyhow::ensure!(!fail_capture, "source access refused");
                    Ok(packet)
                })
            });
        let collector = boss_engine_completion::review_guide_capture::SourcePacketCollector::fixture(collect, packet);
        // This test drives the manual capture path, which never consults
        // the branch verifier; any verifier satisfies the builder.
        let (state, dir) = if enable_dispatch_ready_bus {
            let (temp, db) = boss_work_db::test_support::open_db();
            let cfg = Arc::new(RuntimeConfig::from_parts(
                boss_engine_runtime::config::WorkConfig::builder()
                    .cwd(temp.path().to_path_buf())
                    .db_path(temp.path().join("state.db"))
                    .enable_dispatch_ready_bus(true)
                    .build(),
                None,
            ));
            let state = ServerState::new_arc_with_app_pid_and_merge_probe(
                cfg,
                None,
                None,
                ServerStateOverrides {
                    work_db: Some(db),
                    cube_client: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsCube)),
                    execution_runner: Some(Arc::new(boss_engine_runtime::test_support::AlwaysSucceedsRunner)),
                    source_packet_collector: Some(collector),
                    branch_verifier: Some(Arc::new(SettableHeadRefVerifier::default())),
                    ..Default::default()
                },
            )
            .unwrap();
            (state, temp)
        } else {
            test_server_state_with_source_collector(collector, Arc::new(SettableHeadRefVerifier::default()))
        };
        let db = &state.work_db;
        let product = create_product(db);
        let root = create_active_chore(db, &product, "Existing PR");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?1, repo_remote_url = 'https://github.com/acme/widget' WHERE id = ?2",
                rusqlite::params![PR_URL, root],
            )
            .unwrap();
        Self {
            state,
            _dir: dir,
            root,
            calls,
        }
    }

    fn capture_idle(&self) {
        let db = &self.state.work_db;
        db.persist_pr_review_guide_source_capture(
            &self.root,
            db.allocate_pr_review_guide_source_observation_sequence().unwrap(),
            PrSourceCaptureTrigger::Creation,
            &source_capture_packet(PR_URL, "base", "head"),
        )
        .unwrap();
        assert_eq!(
            db.get_pr_review_guide_summary_for_root(&self.root)
                .unwrap()
                .unwrap()
                .lifecycle,
            "idle"
        );
    }

    async fn request(&self, task_id: &str, token: &str) -> FrontendEvent {
        self.request_with(task_id, token, false).await
    }

    async fn request_with(&self, task_id: &str, token: &str, on_open: bool) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(self.state.clone())
            .work_db(self.state.work_db.clone())
            .sink(sink.clone())
            .session_id("session")
            .request_id("request")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        crate::app::review_guide::handle_generate_review_guide(
            ctx,
            FrontendRequest::GenerateReviewGuide {
                root_task_id: task_id.to_owned(),
                idempotency_token: Some(token.to_owned()),
                on_open,
            },
        )
        .await;
        sink.close();
        let reply = sink.next().await.unwrap();
        assert_eq!(reply.request_id.as_deref(), Some("request"));
        assert!(sink.next().await.is_none());
        reply.payload
    }

    async fn request_summary(&self, series_id: Option<&str>) -> Option<boss_protocol::ReviewGuideSummary> {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(self.state.clone())
            .work_db(self.state.work_db.clone())
            .sink(sink.clone())
            .session_id("session")
            .request_id("request")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        crate::app::review_guide::handle_get_review_guide_summary(
            ctx,
            FrontendRequest::GetReviewGuideSummary {
                root_task_id: self.root.clone(),
                series_id: series_id.map(str::to_owned),
            },
        )
        .await;
        sink.close();
        let reply = sink.next().await.unwrap();
        assert!(sink.next().await.is_none());
        let FrontendEvent::ReviewGuideSummary { summary } = reply.payload else {
            panic!("expected summary reply: {:?}", reply.payload)
        };
        summary
    }

    async fn retry(&self, token: Option<&str>) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .server_state(self.state.clone())
            .work_db(self.state.work_db.clone())
            .sink(sink.clone())
            .session_id("session")
            .request_id("request")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build();
        crate::app::review_guide::handle_retry_review_guide(
            ctx,
            FrontendRequest::RetryReviewGuide {
                root_task_id: self.root.clone(),
                idempotency_token: token.map(str::to_owned),
            },
        )
        .await;
        sink.close();
        let reply = sink.next().await.unwrap();
        assert_eq!(reply.request_id.as_deref(), Some("request"));
        assert!(sink.next().await.is_none());
        reply.payload
    }

    async fn generate(&self, token: &str, already: bool) -> boss_protocol::ReviewGuideAttempt {
        let reply = self.request(&self.root, token).await;
        let FrontendEvent::ReviewGuideRetryQueued {
            root_task_id,
            attempt,
            already_requested,
        } = reply
        else {
            panic!("expected queued reply: {reply:?}")
        };
        assert_eq!(root_task_id, self.root);
        assert_eq!(already_requested, already);
        attempt
    }

    async fn prompt(&self, attempt_id: &str) -> String {
        let db = &self.state.work_db;
        let attempt = db.dispatch_pr_review_guide_attempt(attempt_id, &self.root).unwrap();
        let execution = db.get_execution(attempt.execution_id.as_deref().unwrap()).unwrap();
        let item = db.get_work_item(&self.root).unwrap();
        boss_engine_runtime::runner::compose_worker_spawn(
            db,
            "guide-fixture",
            &execution,
            &item,
            self._dir.path(),
            None,
            boss_execution_runner::WorkerSpawnOpts::builder()
                .review_signal_checks(boss_engine_merge_poller::review_signal_checks_for_owner)
                .build(),
        )
        .await
        .unwrap()
        .prompt_text
    }

    fn screenshot(&self, task: &str, caption: &str) -> String {
        let db = &self.state.work_db;
        let execution = boss_engine_runtime::test_support::create_ready_chore_execution(db, task);
        let image = boss_engine_attachments::IngestedImage {
            content_digest: format!("fixture-{}", execution.id),
            media_type: boss_protocol::AttachmentMediaType::Png,
            pixel_width: 800,
            pixel_height: 600,
            size_bytes: 256,
            source_name: "private-capture.png".to_owned(),
        };
        db.submit_work_attachment(boss_work_db::SubmitAttachmentInput {
            execution_id: &execution.id,
            work_item_id: task,
            image: &image,
            caption,
        })
        .unwrap()
        .unwrap()
        .attachment
        .id
    }

    fn publish_fixture_guide(&self, attempt: &boss_protocol::ReviewGuideAttempt, notice: &str) {
        // Deterministic driver response: tests the contract/publication seam,
        // not whether a live model follows the prose instructions.
        let markdown = format!(
            "# Layout review\n\n## Orientation\nThe app lays out content on screen; this checks one layout adjustment.\n\n## Problem\nThe layout needs verification.\n\n\
             ## Core fix\nThe author reports a layout adjustment.\n\n\
             ## Walkthrough\nThis fixture supplies no source files.\n\n\
             ## Tests\nThe PR describes a layout test run.\n\n\
             ## Evidence\nAuthor-reported: {REPORTED_EVIDENCE}\n\n\
             Source verification is limited: this fixture has no source files; pinned source is needed to assess coverage against the intent.\n\n\
             {notice}\n"
        );
        let db = &self.state.work_db;
        let capture = db
            .get_pr_review_guide_comparison_by_id(&attempt.comparison_id)
            .unwrap()
            .unwrap();
        let guide = boss_review_guide::validate_guide_output_with_resolver(&markdown, &capture.packet, |_, _, _, _| {
            panic!("fixture has no source references")
        })
        .unwrap();
        let PublishReviewGuideOutcome::Published(version) = db
            .publish_pr_review_guide_version(&attempt.id, &guide.markdown, &markdown)
            .unwrap()
        else {
            panic!("expected fixture publication")
        };
        let stored = db.get_pr_review_guide_version(&version.id).unwrap().unwrap();
        assert_eq!(stored.markdown, markdown.trim());
        println!("Fixture-generated guide:\n{}", stored.markdown);
    }
}

#[tokio::test]
async fn guide_evidence_prompt_and_fixture_report_no_registered_screenshots() {
    let f = Fixture::new(false);
    let attempt = f.generate("no-screenshots", false).await;
    let prompt = f.prompt(&attempt.id).await;
    assert!(prompt.contains(&format!("### PR description\n\n## Validation\n\n{REPORTED_EVIDENCE}")));
    assert!(
        prompt.contains("### Registered screenshots\n\nNo screenshots are registered for this task or its revisions.")
    );
    assert!(prompt.contains("section headed exactly `## Evidence`"));
    f.publish_fixture_guide(
        &attempt,
        "No screenshots are registered for this task or its revisions.",
    );
}

#[tokio::test]
async fn guide_evidence_prompt_includes_root_and_revision_screenshots_without_urls() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    let product = create_product(db);
    let revision = create_active_chore(db, &product, "Layout revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?1, status = 'in_review' WHERE id = ?2",
            rusqlite::params![f.root, revision],
        )
        .unwrap();
    let root_image = f.screenshot(&f.root, "Wide layout before the fix");
    let revision_image = f.screenshot(&revision, "Wide layout after the fix");
    assert_eq!(
        db.mark_attachments_reclaimed(std::slice::from_ref(&root_image))
            .unwrap(),
        1
    );
    let unrelated = create_active_chore(db, &product, "Another change");
    let unrelated_image = f.screenshot(&unrelated, "Unrelated evidence");
    let attempt = f.generate("screenshots", false).await;
    let prompt = f.prompt(&attempt.id).await;
    let manifest_text = prompt.split("### Registered screenshots").last().unwrap();
    assert!(manifest_text.starts_with("\n\nScreenshots registered for this task and its revisions:\n\n"));
    assert!(!manifest_text.contains("metadata only"));
    assert!(!manifest_text.contains("not verified"));
    let manifest_start = manifest_text.find('[').unwrap();
    let manifest = serde_json::Deserializer::from_str(&manifest_text[manifest_start..])
        .into_iter::<serde_json::Value>()
        .next()
        .unwrap()
        .unwrap();
    let rows = manifest.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (id, caption, available) in [
        (&root_image, "Wide layout before the fix", false),
        (&revision_image, "Wide layout after the fix", true),
    ] {
        let row = rows.iter().find(|row| row["id"] == *id).unwrap();
        assert_eq!(row["caption"], caption);
        assert_eq!(row["pixel_width"], 800);
        assert_eq!(row["pixel_height"], 600);
        assert_eq!(row["image_available"], available);
        assert_eq!(row.as_object().unwrap().len(), 5);
    }
    for absent in [
        &unrelated_image,
        "Unrelated evidence",
        "private-capture.png",
        "localhost",
        "127.0.0.1",
    ] {
        assert!(!manifest.to_string().contains(absent));
    }
    f.publish_fixture_guide(&attempt, "Screenshots are attached to the task: Wide layout before the fix; Wide layout after the fix (800 × 600 each, described by author captions; images not inspected).");

    // An incremental update must refresh metadata rather than relying on the
    // screenshot notice embedded in the previous guide.
    let new_image = f.screenshot(&revision, "Narrow layout after revision");
    let sequence = db.allocate_pr_review_guide_source_observation_sequence().unwrap();
    let packet = source_capture_packet(PR_URL, "base", "revised-head");
    db.persist_pr_review_guide_source_capture(&f.root, sequence, PrSourceCaptureTrigger::Completion, &packet)
        .unwrap();
    let capture = db.get_latest_pr_review_guide_source_capture(&f.root).unwrap().unwrap();
    db.record_review_guide_revision_head(&f.root, PR_URL, "revised-head", &revision, sequence)
        .unwrap();
    let update = db
        .create_automatic_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id)
        .unwrap();
    let update = db.dispatch_pr_review_guide_attempt(&update.id, &f.root).unwrap();
    assert_eq!(update.prompt_version, boss_review_guide::UPDATE_PROMPT_VERSION);
    let prompt = f.prompt(&update.id).await;
    assert!(prompt.contains("including a refreshed `## Evidence` section"));
    assert!(prompt.contains(&new_image));
    assert!(prompt.contains("Narrow layout after revision"));
}

#[tokio::test]
async fn manual_generation_captures_and_dispatches_with_both_flags_off() {
    let f = Fixture::new(false);
    let attempt = f.generate("initial", false).await;
    let db = &f.state.work_db;
    let capture = db.get_latest_pr_review_guide_source_capture(&f.root).unwrap().unwrap();
    assert_eq!(capture.trigger, "manual");
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    assert_eq!(attempt.status, "running");
    assert_eq!(
        db.get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .lifecycle,
        "generating"
    );
    assert_eq!(f.generate("initial", true).await.id, attempt.id);
    assert_eq!(f.generate("second-click", true).await.id, attempt.id);
    db.fail_pr_review_guide_attempt(&attempt.id, "fixture failure").unwrap();
    assert_eq!(f.generate("second-click", true).await.id, attempt.id);
    assert_eq!(f.generate("initial", true).await.id, attempt.id);
}

async fn dispatch_ready_count(subscription: &mut boss_event_bus::Subscription) -> usize {
    let mut count = 0;
    while let Ok(Some(_)) = tokio::time::timeout(std::time::Duration::from_millis(200), subscription.recv()).await {
        count += 1;
    }
    count
}

/// Generate and Retry persist the queue write first, then kick the scheduler
/// so a queued attempt does not wait for the next heartbeat.
#[tokio::test]
async fn generate_and_retry_wake_the_scheduler() {
    let f = Fixture::with_scheduler_wakeups();
    let mut wakeups = f
        .state
        .execution_coordinator
        .event_bus()
        .subscribe(boss_event_bus::TopicFilter::kind(
            boss_event_bus::EventKind::DispatchReady,
        ));
    assert_eq!(
        dispatch_ready_count(&mut wakeups).await,
        0,
        "nothing wakes before generate"
    );
    let attempt = f.generate("kick-generate", false).await;
    assert!(
        dispatch_ready_count(&mut wakeups).await >= 1,
        "GenerateReviewGuide must kick the scheduler after the durable queue write"
    );
    let FrontendEvent::ReviewGuideRetryQueued { already_requested, .. } = f.retry(Some("kick-generate")).await else {
        panic!("expected a retry reply while the first attempt is still live")
    };
    assert!(already_requested, "a live attempt must be the already-requested path");
    assert!(
        dispatch_ready_count(&mut wakeups).await >= 1,
        "RetryReviewGuide must kick the scheduler on the already-requested path"
    );
    f.state
        .work_db
        .fail_pr_review_guide_attempt(&attempt.id, "fixture failure")
        .unwrap();
    let FrontendEvent::ReviewGuideRetryQueued { already_requested, .. } = f.retry(Some("kick-retry")).await else {
        panic!("expected a retry reply after the first attempt failed")
    };
    assert!(!already_requested, "a failed attempt must admit a replacement");
    assert!(
        dispatch_ready_count(&mut wakeups).await >= 1,
        "RetryReviewGuide must kick the scheduler after admitting a replacement"
    );
}

#[tokio::test]
async fn manual_generation_refuses_a_revision_of_a_markdown_design_root() {
    let f = Fixture::with_markdown_files();
    f.state
        .feature_flags
        .set("review_guide_manual_skip_override", false)
        .unwrap();
    let db = &f.state.work_db;
    db.connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'design' WHERE id = ?1", [f.root.as_str()])
        .unwrap();
    let product = create_product(db);
    let revision = create_active_chore(db, &product, "Revision of a design task");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?1 WHERE id = ?2",
            rusqlite::params![f.root, revision],
        )
        .unwrap();

    let FrontendEvent::ReviewGuideGenerationRefused {
        root_task_id, reason, ..
    } = f.request(&revision, "design-revision").await
    else {
        panic!("expected structured ineligible refusal")
    };
    assert_eq!(root_task_id, revision);
    assert_eq!(reason, boss_protocol::ReviewGuideIneligibleReason::DocOnly);
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    let capture = db.get_latest_pr_review_guide_source_capture(&f.root).unwrap().unwrap();
    assert!(
        db.review_guide_comparison_is_doc_only(&f.root, &capture.comparison_id)
            .unwrap()
    );
    assert!(
        db.live_pr_review_guide_attempts_for_series(&capture.series_id)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn manual_generation_uses_product_repository_without_task_override() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    {
        let conn = db.connect().unwrap();
        conn.execute(
            "UPDATE products SET repo_remote_url = 'https://github.com/acme/widget' WHERE id = (SELECT product_id FROM tasks WHERE id = ?1)",
            [&f.root],
        )
        .unwrap();
        conn.execute("UPDATE tasks SET repo_remote_url = NULL WHERE id = ?1", [&f.root])
            .unwrap();
    }

    let attempt = f.generate("product-repo", false).await;
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    assert_eq!(attempt.status, "running");
    let capture = db.get_latest_pr_review_guide_source_capture(&f.root).unwrap().unwrap();
    assert_eq!(capture.trigger, "manual");
}

#[tokio::test]
async fn existing_idle_comparison_is_refreshed_and_generated() {
    let f = Fixture::new(false);
    f.capture_idle();
    f.generate("idle", false).await;
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn existing_unselected_packet_is_selected_and_generated() {
    let f = Fixture::new(false);
    f.capture_idle();
    f.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_source_series SET selected_comparison_id = NULL WHERE root_task_id = ?1",
            [&f.root],
        )
        .unwrap();
    f.generate("existing", false).await;
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn regenerate_ready_guide_keeps_old_version_and_advances_epoch() {
    let f = Fixture::new(false);
    let first = f.generate("first", false).await;
    let db = &f.state.work_db;
    let PublishReviewGuideOutcome::Published(old) =
        db.publish_pr_review_guide_version(&first.id, "# Old", "old").unwrap()
    else {
        panic!("expected publication")
    };
    let next = f.generate("next", false).await;
    assert!(next.request_epoch > first.request_epoch);
    assert_ne!(next.id, first.id);
    assert_eq!(
        db.get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .readable_version_id
            .as_deref(),
        Some(old.id.as_str())
    );
    let PublishReviewGuideOutcome::Published(new) =
        db.publish_pr_review_guide_version(&next.id, "# New", "new").unwrap()
    else {
        panic!("expected publication")
    };
    assert_ne!(old.id, new.id);
    assert_eq!(db.get_pr_review_guide_version(&old.id).unwrap().unwrap(), *old);
    assert_eq!(f.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn merged_and_closed_prs_can_generate_readable_guides() {
    for pr_state in ["merged", "closed"] {
        let f = Fixture::new(false);
        let db = &f.state.work_db;
        if pr_state == "merged" {
            db.mark_chore_pr_merged(&f.root, PR_URL).unwrap().unwrap();
        } else {
            db.mark_chore_pr_closed_unmerged(&f.root, PR_URL).unwrap().unwrap();
        }
        let attempt = f.generate("done", false).await;
        assert!(matches!(
            db.publish_pr_review_guide_version(&attempt.id, "# Context", "context")
                .unwrap(),
            PublishReviewGuideOutcome::Published(_)
        ));
        assert_eq!(
            db.get_pr_review_guide_summary_for_root(&f.root)
                .unwrap()
                .unwrap()
                .lifecycle,
            "ready"
        );
    }
}

#[tokio::test]
async fn manual_backfill_on_old_sources_survives_retention_during_and_after_generation() {
    let f = Fixture::new(false);
    f.capture_idle();
    let db = &f.state.work_db;
    db.mark_chore_pr_merged(&f.root, PR_URL).unwrap().unwrap();
    db.connect()
        .unwrap()
        .execute("UPDATE pr_review_guide_source_comparisons SET captured_at = '1'", [])
        .unwrap();
    let attempt = f.generate("backfill", false).await;
    db.gc_unreferenced_pr_review_guide_source_artifacts().unwrap();
    assert_eq!(f.generate("backfill", true).await.id, attempt.id);
    let PublishReviewGuideOutcome::Published(version) = db
        .publish_pr_review_guide_version(&attempt.id, "# Backfill", "raw")
        .unwrap()
    else {
        panic!("expected publication")
    };
    db.gc_unreferenced_pr_review_guide_source_artifacts().unwrap();
    assert_eq!(db.get_pr_review_guide_version(&version.id).unwrap().unwrap(), *version);
    assert_eq!(
        db.get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .readable_version_id,
        Some(version.id)
    );
}

#[tokio::test]
async fn missing_pr_or_repository_is_an_explicit_error_before_capture() {
    for (column, expected) in [("pr_url", "no PR URL"), ("repo_remote_url", "no repository remote")] {
        for value in [None, Some(" ")] {
            let f = Fixture::new(false);
            f.state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    "UPDATE products SET repo_remote_url = NULL WHERE id = (SELECT product_id FROM tasks WHERE id = ?1)",
                    [&f.root],
                )
                .unwrap();
            f.state
                .work_db
                .connect()
                .unwrap()
                .execute(
                    &format!("UPDATE tasks SET {column} = ?1 WHERE id = ?2"),
                    rusqlite::params![value, f.root],
                )
                .unwrap();
            let FrontendEvent::WorkError { message } = f.request(&f.root, "missing").await else {
                panic!("expected error")
            };
            assert!(message.contains(expected), "{message}");
            assert_eq!(f.calls.load(Ordering::SeqCst), 0);
        }
    }
}

#[tokio::test]
async fn revision_request_resolves_chain_root_and_echoes_clicked_card() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    let product = create_product(db);
    let revision = create_active_chore(db, &product, "Revision");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?1 WHERE id = ?2",
            rusqlite::params![f.root, revision],
        )
        .unwrap();
    let FrontendEvent::ReviewGuideRetryQueued { root_task_id, .. } = f.request(&revision, "revision").await else {
        panic!("expected queued reply")
    };
    assert_eq!(root_task_id, revision);
    assert!(db.get_latest_pr_review_guide_source_capture(&f.root).unwrap().is_some());
    assert!(db.get_pr_review_guide_summary_for_root(&revision).unwrap().is_none());
}

#[tokio::test]
async fn capture_failure_is_reported_and_does_not_enqueue() {
    let f = Fixture::new(true);
    let FrontendEvent::WorkError { message } = f.request(&f.root, "failure").await else {
        panic!("expected error")
    };
    assert!(message.contains("source access refused"), "{message}");
    let summary = f
        .state
        .work_db
        .get_pr_review_guide_summary_for_root(&f.root)
        .unwrap()
        .unwrap();
    assert!(summary.selected_comparison_id.is_none());
    assert_eq!(summary.request_epoch, 0);
}

#[tokio::test]
async fn replaced_pr_captures_and_admits_the_current_pr_series() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    let retired_url = "https://github.com/acme/widget/pull/90";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            rusqlite::params![retired_url, f.root],
        )
        .unwrap();
    db.persist_pr_review_guide_source_capture(
        &f.root,
        db.allocate_pr_review_guide_source_observation_sequence().unwrap(),
        PrSourceCaptureTrigger::Creation,
        &source_capture_packet(retired_url, "base", "retired"),
    )
    .unwrap();
    let retired = db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    assert!(retired.selected_comparison_id.is_some());
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            rusqlite::params![PR_URL, f.root],
        )
        .unwrap();
    let attempt = f.generate("replacement", false).await;
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    let current = db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    assert_eq!(current.canonical_pr_url, PR_URL);
    assert_eq!(attempt.series_id, current.series_id);
    assert_ne!(attempt.series_id, retired.series_id);
    assert_eq!(Some(attempt.comparison_id), current.selected_comparison_id);
}

#[tokio::test]
async fn get_summary_scoped_to_series_survives_a_pr_replacement() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    let retired_url = "https://github.com/acme/widget/pull/90";
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            rusqlite::params![retired_url, f.root],
        )
        .unwrap();
    db.persist_pr_review_guide_source_capture(
        &f.root,
        db.allocate_pr_review_guide_source_observation_sequence().unwrap(),
        PrSourceCaptureTrigger::Creation,
        &source_capture_packet(retired_url, "base", "retired"),
    )
    .unwrap();
    let retired = db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();

    // A viewer opens the retired PR's guide, then the root gets a
    // replacement PR while that guide stays on screen.
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1 WHERE id = ?2",
            rusqlite::params![PR_URL, f.root],
        )
        .unwrap();
    f.generate("replacement", false).await;
    let current = db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    assert_ne!(current.series_id, retired.series_id);

    // Unscoped (root-only) lookup now returns the *new* series — this is the
    // behaviour a poll keyed only on root_task_id would silently pick up.
    let unscoped = f.request_summary(None).await.unwrap();
    assert_eq!(unscoped.series_id, current.series_id);

    // Scoped to the retired series id, the RPC must keep returning that PR's
    // own summary rather than switching to the replacement's.
    let scoped = f.request_summary(Some(&retired.series_id)).await.unwrap();
    assert_eq!(scoped.series_id, retired.series_id);
    assert_eq!(scoped.canonical_pr_url, retired_url);

    // A series id from a different root's guide must never leak this root's
    // findings back to it.
    assert!(f.request_summary(Some("not-a-real-series")).await.is_none());
}

#[tokio::test]
async fn regeneration_refreshes_a_changed_head() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    db.persist_pr_review_guide_source_capture(
        &f.root,
        db.allocate_pr_review_guide_source_observation_sequence().unwrap(),
        PrSourceCaptureTrigger::Creation,
        &source_capture_packet(PR_URL, "base", "old-head"),
    )
    .unwrap();
    let old = db.get_pr_review_guide_summary_for_root(&f.root).unwrap().unwrap();
    let attempt = f.generate("fresh-head", false).await;
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    assert_ne!(Some(attempt.comparison_id), old.selected_comparison_id);
    assert_eq!(attempt.series_id, old.series_id);
}

fn set_task_columns(f: &Fixture, id: &str, assignments: &str, params: &[&dyn rusqlite::ToSql]) {
    f.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            &format!("UPDATE tasks SET {assignments} WHERE id = ?{}", params.len() + 1),
            {
                let mut all = params.to_vec();
                all.push(&id);
                rusqlite::params_from_iter(all)
            },
        )
        .unwrap();
}

#[tokio::test]
async fn primary_guide_prompt_requires_orientation_and_carries_the_originating_task() {
    let f = Fixture::new(false);
    set_task_columns(
        &f,
        &f.root,
        "description = ?1",
        &[&"People saw the layout jump whenever the window was resized."],
    );
    let attempt = f.generate("primary-orientation", false).await;
    let prompt = f.prompt(&attempt.id).await;
    assert!(prompt.contains("a section headed exactly `## Orientation`, placed first, directly after the title"));
    assert!(prompt.contains("Lead with the goal in the reader's terms"));
    assert!(prompt.contains("### Task context"));
    assert!(prompt.contains("- Title: Existing PR"));
    assert!(prompt.contains("> People saw the layout jump whenever the window was resized."));
    assert!(prompt.contains("None. This guide covers a primary change"));
    assert!(prompt.contains("None. This change is not part of a larger project; do not describe one."));
}

#[tokio::test]
async fn revision_guide_prompt_carries_parent_inputs_revisions_and_project() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    let product = create_product(db);
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.clone(),
            name: "Resizable layout".to_owned(),
            description: Some("Make every screen reflow smoothly when the window changes size.".to_owned()),
            goal: Some("Windows resize without jumping".to_owned()),
            autostart: true,
            no_design_task: true,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    set_task_columns(
        &f,
        &f.root,
        "description = ?1, project_id = ?2",
        &[
            &"People saw the layout jump whenever the window was resized.",
            &project.id,
        ],
    );
    f.state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE projects SET design_doc_path = 'docs/designs/resizable-layout.md' WHERE id = ?1",
            [&project.id],
        )
        .unwrap();
    let later = create_active_chore(db, &product, "Animate the reflow");
    set_task_columns(&f, &later, "project_id = ?1", &[&project.id]);
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO work_item_dependencies (dependent_id, prerequisite_id, relation, created_at)
             VALUES (?1, ?2, 'blocks', '2026-10-28T00:00:00Z')",
            [&later, &f.root],
        )
        .unwrap();
    for (name, via, status, description) in [
        (
            "Address review findings",
            "pr_review:exec_review",
            "done",
            "The reviewer found the minimum width was ignored.",
        ),
        (
            "Fix the failing check",
            "ci-fix:cir_1",
            "in_review",
            "The lint check failed.",
        ),
    ] {
        let revision = create_active_chore(db, &product, name);
        set_task_columns(
            &f,
            &revision,
            "kind = 'revision', parent_task_id = ?1, status = ?2, created_via = ?3, description = ?4",
            &[&f.root, &status, &via, &description],
        );
    }
    let pushed_then_blocked = create_active_chore(db, &product, "Pushed then blocked");
    set_task_columns(
        &f,
        &pushed_then_blocked,
        "kind = 'revision', parent_task_id = ?1, status = 'blocked', created_via = 'human'",
        &[&f.root],
    );
    db.connect()
        .unwrap()
        .execute(
            "INSERT INTO pr_review_guide_revision_heads
             (root_task_id, pr_url, head_sha, revision_task_id, observation_sequence)
             VALUES (?1, ?2, 'blocked-head', ?3, 1)",
            rusqlite::params![&f.root, PR_URL, &pushed_then_blocked],
        )
        .unwrap();
    let parked = create_active_chore(db, &product, "Not started revision");
    set_task_columns(
        &f,
        &parked,
        "kind = 'revision', parent_task_id = ?1, status = 'todo'",
        &[&f.root],
    );

    let attempt = f.generate("revision-orientation", false).await;
    let prompt = f.prompt(&attempt.id).await;
    // Parent PR title/body come from the source context; the originating
    // task description and revisions from the task context.
    assert!(prompt.contains("### PR description"));
    assert!(prompt.contains("> People saw the layout jump whenever the window was resized."));
    assert!(prompt.contains("3 revision(s), oldest first"));
    assert!(prompt.contains("3. human-requested revision (status: blocked)"));
    assert!(prompt.contains("1. review-findings revision (status: done)"));
    assert!(prompt.contains("> The reviewer found the minimum width was ignored."));
    assert!(prompt.contains("2. CI-fix revision (status: in_review)"));
    assert!(!prompt.contains("Not started revision"));
    assert!(prompt.contains(
        "first summarize the PR as a whole (what the original change does and why, as above) and only then say what the revisions change relative to it and why"
    ));
    assert!(prompt.contains("- Project: Resizable layout"));
    assert!(prompt.contains("- Goal: Windows resize without jumping"));
    assert!(prompt.contains("> Make every screen reflow smoothly when the window changes size."));
    assert!(prompt.contains("`docs/designs/resizable-layout.md` on branch `main`"));
    assert!(prompt.contains("Animate the reflow (active) — enabled by this change (later piece)"));
    println!(
        "Rendered revision-guide inputs:\n{}",
        prompt.split("### Task context").nth(1).unwrap()
    );
}

#[tokio::test]
async fn guide_context_fails_loudly_when_the_project_or_root_is_missing() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    // The schema normally forbids a dangling project reference; simulate the
    // corruption the guide must refuse to paper over.
    let conn = db.connect().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
    conn.execute(
        "UPDATE tasks SET project_id = 'project_missing' WHERE id = ?1",
        [&f.root],
    )
    .unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON").unwrap();
    drop(conn);
    let error = format!(
        "{:#}",
        db.review_guide_task_context(&f.root, PR_URL, "head").unwrap_err()
    );
    assert!(error.contains("project project_missing"), "{error}");
    assert!(error.contains("does not exist"), "{error}");

    let error = format!(
        "{:#}",
        db.review_guide_task_context("task_missing", PR_URL, "head")
            .unwrap_err()
    );
    assert!(error.contains("originating task"), "{error}");
}

// ---- review-guide opens ---------------------------------------------------

fn metric(f: &Fixture, name: &str) -> Option<u64> {
    f.state.metrics.counter_value(name)
}

async fn get_content_with(f: &Fixture, version_id: &str, on_open: bool) -> FrontendEvent {
    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(f.state.clone())
        .work_db(f.state.work_db.clone())
        .sink(sink.clone())
        .session_id("session")
        .request_id("request")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    crate::app::review_guide::handle_get_review_guide_content(
        ctx,
        FrontendRequest::GetReviewGuideContent {
            version_id: version_id.to_owned(),
            on_open,
        },
    )
    .await;
    sink.close();
    let reply = sink.next().await.unwrap();
    reply.payload
}

#[tokio::test]
async fn a_generate_on_open_counts_an_open_that_found_no_current_guide() {
    let f = Fixture::new(false);
    let reply = f.request_with(&f.root, "open-1", true).await;
    assert!(
        matches!(reply, FrontendEvent::ReviewGuideRetryQueued { .. }),
        "{reply:?}"
    );
    assert_eq!(metric(&f, "review_guide.opens"), Some(1));
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), Some(1));
    assert_eq!(
        metric(&f, "review_guide.opens.treatment"),
        None,
        "no experiment is running, so no arm is counted"
    );
    // The request itself is the ordinary one: it queued exactly one attempt.
    assert_eq!(
        f.state
            .work_db
            .get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .lifecycle,
        "generating"
    );
}

#[tokio::test]
async fn an_ordinary_generate_click_is_not_an_open() {
    let f = Fixture::new(false);
    f.generate("click", false).await;
    assert_eq!(metric(&f, "review_guide.opens"), None);
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), None);
}

#[tokio::test]
async fn opening_a_current_guide_counts_an_open_and_not_a_missing_guide() {
    let f = Fixture::new(false);
    let first = f.generate("first", false).await;
    let db = &f.state.work_db;
    let PublishReviewGuideOutcome::Published(version) =
        db.publish_pr_review_guide_version(&first.id, "# Guide", "raw").unwrap()
    else {
        panic!("expected publication")
    };
    assert!(matches!(
        get_content_with(&f, &version.id, false).await,
        FrontendEvent::ReviewGuideContent { content: Some(_), .. }
    ));
    assert_eq!(
        metric(&f, "review_guide.opens"),
        None,
        "a refresh or history lookup is not an open"
    );

    assert!(matches!(
        get_content_with(&f, &version.id, true).await,
        FrontendEvent::ReviewGuideContent { content: Some(_), .. }
    ));
    assert_eq!(metric(&f, "review_guide.opens"), Some(1));
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), None);

    // A request raced a publication: the guide was current when it arrived.
    let reply = f.request_with(&f.root, "raced", true).await;
    let FrontendEvent::ReviewGuideRetryQueued {
        attempt,
        already_requested: true,
        ..
    } = reply
    else {
        panic!("{reply:?}")
    };
    assert_eq!(attempt.id, first.id);
    let conn = db.connect().unwrap();
    assert_eq!(
        conn.query_row("SELECT COUNT(*) FROM pr_review_guide_attempts", [], |row| row
            .get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(
        conn.query_row(
            "SELECT COUNT(*) FROM work_executions WHERE kind = ?1",
            ["pr_review_guide"],
            |row| row.get::<_, i64>(0)
        )
        .unwrap(),
        1
    );
    assert_eq!(metric(&f, "review_guide.opens"), Some(2));
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), None);
}

#[tokio::test]
async fn a_guide_for_an_older_comparison_is_not_current_when_the_pr_has_moved() {
    let f = Fixture::new(false);
    let db = &f.state.work_db;
    db.persist_pr_review_guide_source_capture(
        &f.root,
        db.allocate_pr_review_guide_source_observation_sequence().unwrap(),
        PrSourceCaptureTrigger::Creation,
        &source_capture_packet(PR_URL, "base", "old-head"),
    )
    .unwrap();
    let boss_work_db::RetryReviewGuideOutcome::Created(first) =
        db.generate_pr_review_guide(&f.root, PR_URL, Some("first")).unwrap()
    else {
        panic!("expected attempt")
    };
    let PublishReviewGuideOutcome::Published(version) =
        db.publish_pr_review_guide_version(&first.id, "# Guide", "raw").unwrap()
    else {
        panic!("expected publication")
    };
    // Loading the old version is a read; only the generate request marks this open.
    get_content_with(&f, &version.id, false).await;
    let reply = f.request_with(&f.root, "stale-open", true).await;
    assert!(matches!(
        reply,
        FrontendEvent::ReviewGuideRetryQueued {
            already_requested: false,
            ..
        }
    ));
    assert_eq!(metric(&f, "review_guide.opens"), Some(1));
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), Some(1));
}

#[tokio::test]
async fn open_generates_a_guide_at_medium_effort_and_counts_the_open() {
    let f = Fixture::new(false);
    let reply = f.request_with(&f.root, "open-guide", true).await;
    let FrontendEvent::ReviewGuideRetryQueued {
        attempt,
        already_requested: false,
        ..
    } = reply
    else {
        panic!("{reply:?}")
    };
    let stored = f
        .state
        .work_db
        .get_pr_review_guide_attempt(&attempt.id)
        .unwrap()
        .unwrap();
    assert!(matches!(stored.status.as_str(), "queued" | "running"));
    let summary = f
        .state
        .work_db
        .get_pr_review_guide_summary_for_root(&f.root)
        .unwrap()
        .unwrap();
    assert!(matches!(summary.lifecycle.as_str(), "queued" | "generating"));
    let dispatched = f
        .state
        .work_db
        .dispatch_pr_review_guide_attempt(&attempt.id, &f.root)
        .unwrap();
    let execution = f
        .state
        .work_db
        .get_execution(dispatched.execution_id.as_deref().unwrap())
        .unwrap();
    assert_eq!(execution.kind, boss_protocol::ExecutionKind::PrReviewGuide);
    let db = &f.state.work_db;
    let composed = boss_engine_runtime::runner::compose_worker_spawn(
        db,
        "guide-fixture",
        &execution,
        &db.get_work_item(&f.root).unwrap(),
        f._dir.path(),
        None,
        boss_execution_runner::WorkerSpawnOpts::builder()
            .review_signal_checks(boss_engine_merge_poller::review_signal_checks_for_owner)
            .build(),
    )
    .await
    .unwrap();
    assert_eq!(composed.spawn_config.effort_value, Some("medium"));
    assert_eq!(metric(&f, "review_guide.opens"), Some(1));
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), Some(1));
}

#[tokio::test]
async fn opening_a_failed_guide_counts_once_without_retrying() {
    let f = Fixture::new(false);
    let first = f.generate("first", false).await;
    f.state
        .work_db
        .fail_pr_review_guide_attempt(&first.id, "driver failed")
        .unwrap();
    let reply = f.request_with(&f.root, "failed-open", true).await;
    assert!(matches!(reply, FrontendEvent::WorkError { .. }));
    assert_eq!(metric(&f, "review_guide.opens"), Some(1));
    assert_eq!(metric(&f, "review_guide.opens_without_current_guide"), Some(1));
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        f.state
            .work_db
            .get_pr_review_guide_summary_for_root(&f.root)
            .unwrap()
            .unwrap()
            .lifecycle,
        "failed"
    );
}

#[tokio::test]
async fn coalesced_opens_observe_wait_only_for_their_published_attempt_and_comparison() {
    let f = Fixture::new(false);
    let reply = f.request_with(&f.root, "first-open", true).await;
    let FrontendEvent::ReviewGuideRetryQueued { attempt, .. } = reply else {
        panic!("expected attempt")
    };
    let second = f.request_with(&f.root, "second-open", true).await;
    let FrontendEvent::ReviewGuideRetryQueued {
        attempt: coalesced,
        already_requested: true,
        ..
    } = second
    else {
        panic!("expected coalesced attempt")
    };
    assert_eq!(coalesced.id, attempt.id);
    let stored = f
        .state
        .work_db
        .get_pr_review_guide_attempt(&attempt.id)
        .unwrap()
        .unwrap();
    let opened = std::time::Instant::now() - std::time::Duration::from_secs(5);
    f.state.completion_handler.record_review_guide_wait(&stored, opened);
    f.state.completion_handler.record_review_guide_wait(&stored, opened);
    let mut wrong = stored.clone();
    wrong.comparison_id = "different-comparison".to_owned();
    f.state.completion_handler.finish_review_guide_wait(&wrong, true);
    assert_eq!(metric(&f, "review_guide.open_to_guide.count"), None);
    f.state
        .work_db
        .publish_pr_review_guide_version(&attempt.id, "# Guide", "raw")
        .unwrap();
    f.state.completion_handler.finish_review_guide_wait(&stored, true);
    assert_eq!(metric(&f, "review_guide.open_to_guide.count"), Some(4));
    assert!(metric(&f, "review_guide.open_to_guide.sum_ms").unwrap() >= 10_000);
    assert_eq!(metric(&f, "review_guide.open_to_guide.seconds_le_1"), Some(2));
    assert_eq!(metric(&f, "review_guide.open_to_guide.seconds_le_inf"), Some(4));
    f.state.completion_handler.finish_review_guide_wait(&stored, true);
    assert_eq!(metric(&f, "review_guide.open_to_guide.count"), Some(4));
    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(f.state.clone())
        .work_db(f.state.work_db.clone())
        .sink(sink.clone())
        .session_id("session")
        .request_id("metrics")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    crate::app::metrics::handle_metrics_list_live(ctx, FrontendRequest::MetricsListLive).await;
    sink.close();
    let FrontendEvent::MetricsListLiveResult { entries } = sink.next().await.unwrap().payload else {
        panic!("expected metrics")
    };
    let entry = entries
        .iter()
        .find(|entry| entry.name == "review_guide.open_to_guide.count")
        .unwrap();
    assert_eq!(entry.value, 4);
    assert!(!entry.stale);
    let failed = f.generate("failed", false).await;
    let stored = f
        .state
        .work_db
        .get_pr_review_guide_attempt(&failed.id)
        .unwrap()
        .unwrap();
    f.state.completion_handler.record_review_guide_wait(&stored, opened);
    f.state
        .work_db
        .fail_pr_review_guide_attempt(&failed.id, "driver failed")
        .unwrap();
    f.state.completion_handler.finish_review_guide_wait(&stored, false);
    f.state.completion_handler.finish_review_guide_wait(&stored, true);
    assert_eq!(metric(&f, "review_guide.open_to_guide.count"), Some(4));
}

#[tokio::test]
async fn on_demand_generation_refuses_markdown_design_and_still_serves_implementation_work() {
    let f = Fixture::with_markdown_files();
    f.state
        .feature_flags
        .set("review_guide_manual_skip_override", false)
        .unwrap();
    let db = &f.state.work_db;
    let product = create_product(db);
    let project = db
        .create_project(boss_protocol::CreateProjectInput {
            product_id: product.clone(),
            name: "Project with a design doc".to_owned(),
            description: None,
            goal: None,
            autostart: true,
            no_design_task: false,
            design_reasoning_effort_xhigh: false,
        })
        .unwrap();
    let design = db
        .list_tasks(&product, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|task| task.kind == boss_protocol::TaskKind::Design)
        .expect("project should auto-create a design task");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET pr_url = ?1, repo_remote_url = 'https://github.com/acme/widget' WHERE id = ?2",
            rusqlite::params![PR_URL, design.id],
        )
        .unwrap();

    let calls_before = f.calls.load(Ordering::SeqCst);
    let reply = f.request(&design.id, "design-ineligible").await;
    let FrontendEvent::ReviewGuideGenerationRefused {
        root_task_id,
        reason,
        message,
    } = reply
    else {
        panic!("expected structured ineligible refusal, got {reply:?}")
    };
    assert_eq!(root_task_id, design.id);
    assert_eq!(reason, boss_protocol::ReviewGuideIneligibleReason::DocOnly);
    assert_eq!(message, "No guide: doc-only PR");
    assert_eq!(
        f.calls.load(Ordering::SeqCst),
        calls_before + 1,
        "source capture supplies the changed paths before eligibility is decided"
    );

    // An implementation work item with an open PR still goes through the
    // normal manual generation path.
    let implementation = Fixture::new(false);
    let reply = implementation
        .request(&implementation.root, "implementation-eligible")
        .await;
    let FrontendEvent::ReviewGuideRetryQueued {
        root_task_id, attempt, ..
    } = reply
    else {
        panic!("expected queued generation for eligible implementation, got {reply:?}")
    };
    assert_eq!(root_task_id, implementation.root);
    assert_eq!(attempt.status, "running");
}

#[tokio::test]
async fn explicit_generation_overrides_document_skip_but_open_does_not() {
    let f = Fixture::with_markdown_files();
    f.state
        .work_db
        .connect()
        .unwrap()
        .execute("UPDATE tasks SET kind = 'design' WHERE id = ?1", [&f.root])
        .unwrap();
    assert!(matches!(
        f.request_with(&f.root, "open", true).await,
        FrontendEvent::ReviewGuideGenerationRefused { .. }
    ));
    assert_eq!(f.calls.load(Ordering::SeqCst), 1);
    let FrontendEvent::ReviewGuideRetryQueued {
        attempt,
        already_requested,
        ..
    } = f.request(&f.root, "explicit").await
    else {
        panic!("expected queued guide")
    };
    assert!(!already_requested);
    let FrontendEvent::ReviewGuideRetryQueued {
        attempt: repeated,
        already_requested,
        ..
    } = f.request(&f.root, "repeated").await
    else {
        panic!("expected existing guide")
    };
    assert!(already_requested);
    assert_eq!(repeated.id, attempt.id);
}
