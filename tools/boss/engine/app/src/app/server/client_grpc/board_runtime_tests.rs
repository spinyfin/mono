use super::*;
use crate::app::tests::test_server_state;
use boss_work_db::WorkDbTestCreators;

pub(super) fn test_runtime(
    state: &Arc<ServerState>,
) -> (
    Arc<AppBoardRuntime>,
    tokio::sync::broadcast::Sender<BoardChange>,
    tokio::sync::mpsc::UnboundedReceiver<(String, bool)>,
) {
    let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
    let (watch_tx, watch_rx) = tokio::sync::mpsc::unbounded_channel();
    let runtime = Arc::new(AppBoardRuntime {
        state: state.clone(),
        auth: boss_client_auth::ClientAuthStore::open((*state.work_db).clone()).unwrap(),
        merge_idempotency: Arc::new(crate::app::review::PhoneMergeIdempotencyStore::default()),
        changes_tx: changes_tx.clone(),
        watch_tx,
    });
    (runtime, changes_tx, watch_rx)
}

fn store_screenshot(
    state: &Arc<ServerState>,
    work_item_id: &str,
    caption: &str,
    bytes: &[u8],
    write_blob: bool,
) -> boss_protocol::WorkAttachment {
    use boss_engine_attachments::IngestedImage;
    use boss_protocol::AttachmentMediaType;
    let content_digest = boss_engine_attachments::store::digest_hex(bytes);
    if write_blob {
        state
            .attachment_store
            .write_blob(&content_digest, AttachmentMediaType::Png, bytes)
            .unwrap();
    }
    let image = IngestedImage {
        content_digest,
        media_type: AttachmentMediaType::Png,
        pixel_width: 900,
        pixel_height: 1600,
        size_bytes: bytes.len() as u64,
        source_name: "evidence.png".to_owned(),
    };
    state
        .work_db
        .submit_work_attachment(boss_work_db::SubmitAttachmentInput {
            execution_id: "exec-screenshot-test",
            work_item_id,
            image: &image,
            caption,
        })
        .unwrap()
        .unwrap()
        .attachment
}

async fn publish_product_invalidation(state: &Arc<ServerState>, product_id: &str, revision: u64) {
    let topic = work_product_topic(product_id);
    let event = FrontendEvent::TopicEvent {
        topic: topic.clone(),
        revision,
        origin_session_id: "test-session".to_owned(),
        origin_request_id: None,
        event: TopicEventPayload::WorkInvalidated {
            reason: "test".to_owned(),
            product_id: Some(product_id.to_owned()),
            item_ids: Vec::new(),
            class: boss_protocol::InvalidationClass::Structural,
        },
    };
    state
        .topic_broker
        .publish(&topic, FrontendEventEnvelope::push_with_revision(revision, event))
        .await;
}

#[tokio::test]
async fn unknown_product_and_invalid_work_item_ids_return_not_found() {
    let (state, _dir) = test_server_state();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);

    let err = runtime
        .load_navigator_snapshot("prod_does_not_exist")
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::NotFound);

    for bad_id in ["nope", "prod_does_not_exist", "cmt_missing", "task_missing"] {
        let err = runtime.get_work_item(bad_id).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound, "expected NOT_FOUND for {bad_id}");
    }
}

#[tokio::test]
async fn forwarder_subscribes_emits_catch_up_forwards_updates_unwatches_and_rewatches() {
    let (state, _dir) = test_server_state();
    let product_id = boss_work_db::test_support::create_product(&state.work_db);
    let (runtime, changes_tx, watch_rx) = test_runtime(&state);
    let mut rx = runtime.subscribe_board_changes();

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (_watchers_tx, watchers_rx) = tokio::sync::watch::channel(0usize);
    let (status_tx, _status_rx) = tokio::sync::watch::channel(snapshot(&state).await);
    let session = ForwarderSession::register(&state).await;
    let sink = session.sink.clone();
    let handle = spawn_client_event_forwarder(
        ClientEventForwarder::builder()
            .state(state.clone())
            .session(session)
            .shutdown(shutdown_rx)
            .status(StatusChannels {
                watchers: watchers_rx,
                tx: status_tx,
            })
            .board(BoardChannels { changes_tx, watch_rx })
            .build(),
    );

    // Initial snapshot succeeds for the real product.
    let initial = runtime.load_navigator_snapshot(&product_id).await.unwrap();
    assert!(initial.cards.is_empty());

    // Watching a product emits an immediate catch-up BoardChange after
    // subscribing to its broker topic (closing the subscribe/load race).
    runtime.set_product_watched(&product_id, true);
    let catch_up = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("expected catch-up BoardChange after watch")
        .unwrap();
    assert_eq!(catch_up.product_id, product_id);

    // Publishing on the broker topic delivers a BoardChange while watched.
    publish_product_invalidation(&state, &product_id, 42).await;
    let live = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("expected live BoardChange while watched")
        .unwrap();
    assert_eq!(live.product_id, product_id);
    assert_eq!(live.revision, 42);

    // Unwatching stops forwarding.
    runtime.set_product_watched(&product_id, false);
    tokio::time::sleep(Duration::from_millis(50)).await;
    publish_product_invalidation(&state, &product_id, 43).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err(),
        "unwatched product must not forward BoardChange"
    );

    // Rewatching emits another catch-up change and resumes forwarding.
    runtime.set_product_watched(&product_id, true);
    let rewatch_catch_up = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("expected catch-up BoardChange after rewatch")
        .unwrap();
    assert_eq!(rewatch_catch_up.product_id, product_id);
    publish_product_invalidation(&state, &product_id, 44).await;
    let rewatch_live = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("expected live BoardChange after rewatch")
        .unwrap();
    assert_eq!(rewatch_live.revision, 44);

    // Losing the session registers a new one, resubscribes the watched
    // product and emits a catch-up change, after which forwarding resumes.
    sink.shutdown_with_reason(boss_rpc_session_queue::session_end::SessionEndReason::SlowConsumer);
    let recovered = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("expected catch-up BoardChange after the session was lost")
        .unwrap();
    assert_eq!(recovered.product_id, product_id);
    publish_product_invalidation(&state, &product_id, 45).await;
    let recovered_live = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("expected live BoardChange on the new session")
        .unwrap();
    assert_eq!(recovered_live.revision, 45);

    let _ = shutdown_tx.send(true);
    let _ = handle.await;
}

#[tokio::test]
async fn phone_open_counts_once_and_does_not_start_generation() {
    let (state, _dir) = test_server_state();
    let (root, series) = boss_work_db::test_support::seed_published_guide(&state.work_db, 21);
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let attempts_before: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM pr_review_guide_attempts WHERE series_id = ?1",
            [&series],
            |row| row.get(0),
        )
        .unwrap();

    let first = runtime.get_review_guide(&root, true).await.unwrap();
    let first_guide = first.guide.as_ref().expect("readable guide");
    assert!(first_guide.markdown.contains("Original quote"));
    let retry = runtime.get_review_guide(&root, false).await.unwrap();
    assert_eq!(
        retry.guide.as_ref().map(|guide| guide.version_id.as_str()),
        Some(first_guide.version_id.as_str())
    );

    assert_eq!(
        state
            .metrics
            .counter_value(crate::app::review_guide::REVIEW_GUIDE_OPENS_METRIC),
        Some(1)
    );
    let viewed: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM task_status_audit WHERE work_item_id = ?1 AND property = ?2",
            rusqlite::params![root, "review_guide_viewed"],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(viewed, 1);
    let attempts_after: i64 = state
        .work_db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM pr_review_guide_attempts WHERE series_id = ?1",
            [&series],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(attempts_after, attempts_before);
}

#[tokio::test]
async fn phone_get_work_item_carries_review_guide_summary() {
    let (state, _dir) = test_server_state();
    let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 22);
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let item = runtime.get_work_item(&root).await.unwrap();
    let summary = item.review_guide.expect("summary");
    assert_eq!(
        summary.state,
        i32::from(client_review_guide::review_guide_state("ready"))
    );
    assert!(summary.current);
    assert!(summary.readable_version_id.is_some());
}

#[tokio::test]
async fn phone_document_is_named_on_the_item_and_fetched_fresh_on_each_read() {
    use boss_work_db::test_support::{create_active_chore, create_product};
    let source = boss_rpc_work_catalog::design_docs::test_source::FakeSource::new();
    let (state, _dir) = crate::app::tests::test_server_state_with_overrides(
        ServerStateOverrides::builder()
            .design_docs(Arc::new(boss_engine_design_docs::DesignDocsService::with_source(
                source.clone(),
            )))
            .build(),
    );
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let product_id = create_product(&state.work_db);
    let plain = create_active_chore(&state.work_db, &product_id, "no document");
    let chore = create_active_chore(&state.work_db, &product_id, "writes a document");
    state
        .work_db
        .set_task_doc_pointer(&chore, None, Some("boss/exec_x"), Some("docs/a.md"))
        .unwrap();

    let item = runtime.get_work_item(&chore).await.unwrap();
    assert_eq!(item.document.expect("document").path, "docs/a.md");
    assert_eq!(runtime.get_work_item_document(&chore).await.unwrap(), "# doc");
    assert_eq!(runtime.get_work_item_document(&chore).await.unwrap(), "# doc");
    assert_eq!(source.blob_calls.load(std::sync::atomic::Ordering::SeqCst), 2);

    assert_eq!(runtime.get_work_item(&plain).await.unwrap().document, None);
    for id in [plain.as_str(), product_id.as_str(), "task_missing"] {
        let status = runtime.get_work_item_document(id).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::NotFound, "{id}");
    }

    state.feature_flags.set(CLIENT_WORK_ITEM_DOCUMENT_FLAG, false).unwrap();
    assert_eq!(runtime.get_work_item(&chore).await.unwrap().document, None);
    let status = runtime.get_work_item_document(&chore).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn phone_none_generating_and_failed_are_typed_success() {
    use boss_work_db::WorkItemPatch;
    let (state, _dir) = test_server_state();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);

    let none = boss_work_db::test_support::create_active_chore(
        &state.work_db,
        &boss_work_db::test_support::create_product(&state.work_db),
        "none",
    );
    let none_reply = runtime.get_review_guide(&none, false).await.unwrap();
    assert_eq!(none_reply.state, i32::from(client_review_guide::review_guide_state("")));
    assert!(none_reply.guide.is_none());

    let generating_root = boss_work_db::test_support::create_active_chore(
        &state.work_db,
        &boss_work_db::test_support::create_product(&state.work_db),
        "generating",
    );
    state
        .work_db
        .update_work_item(
            &generating_root,
            WorkItemPatch {
                pr_url: Some("https://github.com/acme/widget/pull/41".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let (series, comparison) = boss_work_db::test_support::seed_review_guide_series_for_pr(
        &state.work_db,
        &generating_root,
        "https://github.com/acme/widget/pull/41",
        "base",
        "head",
    );
    let attempt = state
        .work_db
        .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
        .unwrap();
    let execution = state
        .work_db
        .create_pr_review_guide_execution(&comparison, "acme/widget")
        .unwrap();
    state
        .work_db
        .bind_pr_review_guide_attempt_execution(&attempt.id, &execution.id)
        .unwrap();
    let generating = runtime.get_review_guide(&generating_root, false).await.unwrap();
    assert_eq!(
        generating.state,
        i32::from(client_review_guide::review_guide_state("generating"))
    );
    assert!(generating.guide.is_none());

    let failed_root = boss_work_db::test_support::create_active_chore(
        &state.work_db,
        &boss_work_db::test_support::create_product(&state.work_db),
        "failed",
    );
    state
        .work_db
        .update_work_item(
            &failed_root,
            WorkItemPatch {
                pr_url: Some("https://github.com/acme/widget/pull/42".into()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
    let (series, comparison) = boss_work_db::test_support::seed_review_guide_series_for_pr(
        &state.work_db,
        &failed_root,
        "https://github.com/acme/widget/pull/42",
        "base",
        "head",
    );
    let attempt = state
        .work_db
        .create_pr_review_guide_attempt(&series, &comparison, "review-guide-v1")
        .unwrap();
    state
        .work_db
        .fail_pr_review_guide_attempt(&attempt.id, "model refused")
        .unwrap();
    let failed = runtime.get_review_guide(&failed_root, false).await.unwrap();
    assert_eq!(
        failed.state,
        i32::from(client_review_guide::review_guide_state("failed"))
    );
    assert!(failed.guide.is_none());
    assert_eq!(failed.error.as_deref(), Some("model refused"));

    let missing = runtime.get_review_guide("task_missing", false).await.unwrap_err();
    assert_eq!(missing.code(), tonic::Code::NotFound);
}

#[tokio::test]
async fn phone_guide_at_and_above_the_markdown_bound() {
    let (state, _dir) = test_server_state();
    let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 23);
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let version_id = state
        .work_db
        .lookup_review_guide(&root, None)
        .unwrap()
        .version
        .unwrap()
        .id;
    let at_bound = "b".repeat(boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES);
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_versions SET markdown = ?1 WHERE id = ?2",
            rusqlite::params![at_bound, version_id],
        )
        .unwrap();
    let at = runtime.get_review_guide(&root, false).await.unwrap();
    assert_eq!(at.guide.as_ref().unwrap().markdown, at_bound);

    let above = "c".repeat(boss_client_grpc::review_guide::MAX_REVIEW_GUIDE_MARKDOWN_BYTES + 1);
    state
        .work_db
        .connect()
        .unwrap()
        .execute(
            "UPDATE pr_review_guide_versions SET markdown = ?1 WHERE id = ?2",
            rusqlite::params![above, version_id],
        )
        .unwrap();
    let oversize = runtime.get_review_guide(&root, false).await.unwrap();
    assert_eq!(oversize.guide.as_ref().unwrap().markdown, above);
    boss_client_grpc::review_guide::refuse_unary_oversize(&oversize).unwrap_err();
}

/// The Mac viewer's two handlers, driven through their real dispatch path.
async fn mac_guide(
    state: &Arc<ServerState>,
    root: &str,
) -> (boss_protocol::ReviewGuideSummary, boss_protocol::ReviewGuideVersion) {
    use crate::app::review_guide::{handle_get_review_guide_content, handle_get_review_guide_summary};
    use crate::app::tests::make_session_sink;
    use crate::app::{Dispatch, FrontendEvent};

    async fn sole_response(sink: &crate::app::SessionSink) -> FrontendEvent {
        sink.close();
        let response = sink.next().await.expect("handler must send a response").payload;
        assert!(sink.next().await.is_none(), "handler must send exactly one response");
        response
    }
    let dispatch = |sink: &Arc<crate::app::SessionSink>| {
        Dispatch::builder()
            .server_state(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .session_id("session-test")
            .request_id("req-1")
            .recv_instant(std::time::Instant::now())
            .decode_ms(0.0)
            .build()
    };

    let sink = make_session_sink();
    handle_get_review_guide_summary(
        dispatch(&sink),
        boss_protocol::rpc::GetReviewGuideSummary {
            root_task_id: root.to_owned(),
            series_id: None,
        },
    )
    .await;
    let FrontendEvent::ReviewGuideSummary { summary } = sole_response(&sink).await else {
        panic!("expected ReviewGuideSummary");
    };
    let summary = summary.expect("Mac summary");
    let version_id = summary.readable_version_id.clone().expect("readable version");

    let sink = make_session_sink();
    handle_get_review_guide_content(
        dispatch(&sink),
        boss_protocol::rpc::GetReviewGuideContent {
            version_id,
            on_open: false,
        },
    )
    .await;
    let FrontendEvent::ReviewGuideContent { content, .. } = sole_response(&sink).await else {
        panic!("expected ReviewGuideContent");
    };
    (summary, content.expect("Mac content"))
}

#[tokio::test]
async fn phone_and_mac_return_the_same_guide_by_root_and_revision() {
    use boss_work_db::{CreateRevisionInput, FakePrStateChecker, PrOpenState};
    let (state, _dir) = test_server_state();
    let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 24);
    let revision = state
        .work_db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("phone parity revision")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let (mac_summary, mac_content) = mac_guide(&state, &root).await;

    for id in [&root, &revision.id] {
        let phone = runtime.get_review_guide(id, false).await.unwrap();
        let phone_guide = phone.guide.as_ref().expect("phone guide");
        assert_eq!(
            Some(phone_guide.version_id.as_str()),
            mac_summary.readable_version_id.as_deref()
        );
        assert_eq!(phone_guide.version_id, mac_content.id);
        assert_eq!(phone_guide.markdown, mac_content.markdown);
        assert!(phone_guide.current, "the seeded guide is current");
        assert_eq!(
            phone
                .findings
                .as_ref()
                .map(|findings| (findings.status_text.as_str(), findings.addendum_markdown.as_str())),
            mac_summary
                .findings
                .as_ref()
                .map(|findings| (findings.status_text.as_str(), findings.addendum_markdown.as_str()))
        );
        let item = runtime.get_work_item(id).await.unwrap();
        assert!(item.review_guide.expect("WorkItem summary").current);
    }
}

#[tokio::test]
async fn phone_serves_an_outdated_guide_marked_not_current() {
    let (state, _dir) = test_server_state();
    let (root, _) = boss_work_db::test_support::seed_published_guide(&state.work_db, 25);
    // A later capture moves the series to a newer comparison while the
    // published version stays readable.
    let mut packet = boss_work_db::test_support::review_guide_source_packet("base2", "head2");
    packet.canonical_pr_url = "https://github.com/acme/widget/pull/25".to_owned();
    packet.pr_number = 25;
    state
        .work_db
        .persist_pr_review_guide_source_capture(&root, 2, boss_work_db::PrSourceCaptureTrigger::Poller, &packet)
        .unwrap();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let (mac_summary, mac_content) = mac_guide(&state, &root).await;

    let phone = runtime.get_review_guide(&root, false).await.unwrap();
    let guide = phone.guide.as_ref().expect("an outdated guide is still readable");
    assert!(!guide.current);
    assert_eq!(guide.markdown, mac_content.markdown);
    assert_eq!(
        Some(guide.version_id.as_str()),
        mac_summary.readable_version_id.as_deref()
    );

    let item = runtime.get_work_item(&root).await.unwrap();
    let summary = item.review_guide.expect("WorkItem summary");
    assert!(!summary.current);
    assert_eq!(Some(guide.version_id.as_str()), summary.readable_version_id.as_deref());
}
#[tokio::test]
async fn screenshot_list_and_fetch_cover_revision_family_and_refuse_outside_images() {
    use std::io::Read;

    use boss_work_db::{CreateRevisionInput, FakePrStateChecker, PrOpenState, WorkItemPatch};

    let (state, _dir) = test_server_state();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let product_id = boss_work_db::test_support::create_product(&state.work_db);
    let root = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "root");
    state
        .work_db
        .update_work_item(
            &root,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/spinyfin/mono/pull/4999".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let revision = state
        .work_db
        .create_revision(
            CreateRevisionInput::builder()
                .parent_task_id(&root)
                .description("screenshot revision")
                .build(),
            &FakePrStateChecker::always(PrOpenState::Open),
        )
        .unwrap();
    let other = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "other");
    let empty = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "empty");

    let empty_list = runtime.list_work_item_screenshots(&empty).await.unwrap();
    assert_eq!(empty_list.root_id, empty);
    assert_eq!(empty_list.current_revision_seq, Some(0));
    assert!(empty_list.screenshots.is_empty());
    assert!(!runtime.get_work_item(&empty).await.unwrap().screenshots_available);

    let root_bytes = b"root screenshot bytes";
    let revision_bytes = b"revision screenshot bytes";
    let root_attachment = store_screenshot(&state, &root, "Before", root_bytes, true);
    let revision_attachment = store_screenshot(&state, &revision.id, "After", revision_bytes, true);
    let other_attachment = store_screenshot(&state, &other, "Other task", b"other", true);
    let missing_attachment = store_screenshot(&state, &root, "Missing", b"missing", false);

    let list = runtime.list_work_item_screenshots(&root).await.unwrap();
    assert_eq!(list.root_id, root);
    // Revision has not run yet (todo), so current revision is still the root (0).
    assert_eq!(list.current_revision_seq, Some(0));
    let screenshots = list.screenshots;
    let listed: std::collections::HashMap<_, _> = screenshots
        .iter()
        .map(|shot| (shot.screenshot_id.as_str(), shot))
        .collect();
    assert_eq!(listed.len(), 3);
    assert_eq!(listed[root_attachment.id.as_str()].work_item_id, root);
    assert_eq!(listed[revision_attachment.id.as_str()].work_item_id, revision.id);
    assert_eq!(listed[revision_attachment.id.as_str()].revision_seq, Some(1));

    // A revision id resolves the same family and order.
    let from_revision_list = runtime.list_work_item_screenshots(&revision.id).await.unwrap();
    assert_eq!(from_revision_list.root_id, root);
    assert_eq!(from_revision_list.current_revision_seq, Some(0));
    let from_revision = from_revision_list.screenshots;
    assert_eq!(
        from_revision
            .iter()
            .map(|shot| shot.screenshot_id.as_str())
            .collect::<Vec<_>>(),
        screenshots
            .iter()
            .map(|shot| shot.screenshot_id.as_str())
            .collect::<Vec<_>>()
    );

    // The root may fetch a revision's bytes, but not another task's row.
    let content = runtime
        .get_work_item_screenshot(&root, &revision_attachment.id)
        .await
        .unwrap();
    assert_eq!(content.screenshot.work_item_id, revision.id);
    let mut bytes = Vec::new();
    content.reader.take(u64::MAX).read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, revision_bytes);

    let wrong_family = runtime
        .get_work_item_screenshot(&root, &other_attachment.id)
        .await
        .unwrap_err();
    assert_eq!(wrong_family.code(), tonic::Code::NotFound);
    let unknown = runtime
        .get_work_item_screenshot(&root, "atc_unknown")
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), tonic::Code::NotFound);
    let missing = runtime
        .get_work_item_screenshot(&root, &missing_attachment.id)
        .await
        .unwrap_err();
    assert_eq!(missing.code(), tonic::Code::NotFound);

    // Retention tombstones stay listable and carry their actual date.
    state
        .work_db
        .mark_attachments_reclaimed(std::slice::from_ref(&revision_attachment.id))
        .unwrap();
    let after_reclaim = runtime.list_work_item_screenshots(&root).await.unwrap().screenshots;
    let reclaimed = after_reclaim
        .iter()
        .find(|shot| shot.screenshot_id == revision_attachment.id)
        .unwrap();
    assert!(reclaimed.reclaimed_at.is_some());
    let removed = runtime
        .get_work_item_screenshot(&root, &revision_attachment.id)
        .await
        .unwrap_err();
    assert_eq!(removed.code(), tonic::Code::FailedPrecondition);

    let item = runtime.get_work_item(&root).await.unwrap();
    assert!(item.screenshots_available);
}

#[tokio::test]
async fn screenshots_are_hidden_and_refused_when_the_flag_is_off() {
    let (state, _dir) = test_server_state();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let product_id = boss_work_db::test_support::create_product(&state.work_db);
    let root = boss_work_db::test_support::create_active_chore(&state.work_db, &product_id, "root");
    let attachment = store_screenshot(&state, &root, "Before", b"bytes", true);
    state
        .feature_flags
        .set(boss_feature_flags::CLIENT_WORK_ITEM_SCREENSHOTS_FLAG, false)
        .unwrap();

    let item = runtime.get_work_item(&root).await.unwrap();
    assert!(!item.screenshots_available);
    assert_eq!(
        runtime.list_work_item_screenshots(&root).await.unwrap_err().code(),
        tonic::Code::Unimplemented
    );
    assert_eq!(
        runtime
            .get_work_item_screenshot(&root, &attachment.id)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unimplemented
    );
}

#[tokio::test]
async fn paired_device_ticks_checklist_item_and_respects_kill_switch() {
    let (state, _dir) = test_server_state();
    let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
    let product_id = boss_work_db::test_support::create_product(&state.work_db);
    let initial = "- [ ] first\n- [ ] second\n";
    let task = state
        .work_db
        .create_chore(
            boss_work_db::CreateChoreInput::builder()
                .product_id(&product_id)
                .name("Checklist")
                .description(initial)
                .human_driven(true)
                .build(),
        )
        .unwrap();
    let caller = BoardWriteCaller::PairedDevice {
        device_id: "dev_ios_1".to_owned(),
    };

    let updated = runtime
        .set_description_checklist_item(
            caller.clone(),
            ClientSetDescriptionChecklistItemRequest {
                work_item_id: task.id.clone(),
                line: 2,
                checked: true,
                seen_description: initial.to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.description_markdown, "- [ ] first\n- [x] second\n");

    // Repeating the same state is a harmless no-op.
    let repeated = runtime
        .set_description_checklist_item(
            caller.clone(),
            ClientSetDescriptionChecklistItemRequest {
                work_item_id: task.id.clone(),
                line: 2,
                checked: true,
                seen_description: initial.to_owned(),
            },
        )
        .await
        .unwrap();
    assert_eq!(repeated.description_markdown, "- [ ] first\n- [x] second\n");

    // Turning the kill switch off refuses phone ticks with Unimplemented.
    state
        .feature_flags
        .set(crate::flags::DESCRIPTION_CHECKLIST_TICKING.name, false)
        .unwrap();
    let err = runtime
        .set_description_checklist_item(
            caller,
            ClientSetDescriptionChecklistItemRequest {
                work_item_id: task.id,
                line: 1,
                checked: true,
                seen_description: updated.description_markdown,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code(), tonic::Code::Unimplemented);
}

#[tokio::test]
async fn fixture_forwarder_refreshes_status_with_attributed_product_list() {
    use boss_engine_callback_registry::{CallbackRegistry, FixtureDriver, StatementCoverage};

    let (state, _dir) = test_server_state();
    let product_id = boss_work_db::test_support::create_product(&state.work_db);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (_watchers_tx, watchers_rx) = tokio::sync::watch::channel(0usize);
    let (status_tx, status_rx) = tokio::sync::watch::channel(snapshot(&state).await);
    let (changes_tx, _) = tokio::sync::broadcast::channel(BOARD_CHANGE_CHANNEL_CAPACITY);
    let (_watch_tx, watch_rx) = tokio::sync::mpsc::unbounded_channel();
    let session = ForwarderSession::register(&state).await;
    let registry = CallbackRegistry::for_fixtures();
    let handle = registry.sync_scope(|| {
        spawn_client_event_forwarder(
            ClientEventForwarder::builder()
                .state(state.clone())
                .session(session)
                .shutdown(shutdown_rx)
                .status(StatusChannels {
                    watchers: watchers_rx,
                    tx: status_tx,
                })
                .board(BoardChannels { changes_tx, watch_rx })
                .build(),
        )
    });
    let coverage = Arc::new(StatementCoverage::new());
    let driver = FixtureDriver::new(registry.clone(), coverage.clone());
    let registration = registry
        .find_by_name("client_event_forwarder")
        .pop()
        .expect("client event forwarder registration");
    let completion = driver.invoke(registration.id()).await.unwrap();
    assert!(completion.outcome.error.is_none());
    assert!(
        coverage.statement_count(registration.id()) > 0,
        "status refresh must attribute list_products"
    );
    let status = status_rx.borrow().clone();
    assert!(
        status.products.iter().any(|product| product.product_id == product_id),
        "published snapshot must include the seeded product"
    );
    let _ = shutdown_tx.send(true);
    handle.abort();
}
