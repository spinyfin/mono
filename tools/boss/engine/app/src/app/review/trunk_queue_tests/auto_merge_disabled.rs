use super::*;

#[derive(Default)]
struct AutoMergeDisabledExecutor {
    calls: std::sync::atomic::AtomicUsize,
    behind: bool,
}

#[async_trait::async_trait]
impl merge_when_ready::DirectMergeExecutor for AutoMergeDisabledExecutor {
    async fn disarm(&self, _pr_url: &str) -> anyhow::Result<()> {
        panic!("a refused merge request must not need disarming")
    }

    async fn execute(&self, _pr_url: &str) -> anyhow::Result<merge_when_ready::DirectMergeSuccess> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.behind {
            return Err(merge_when_ready::WaitingForBranchUpdate {
                head_sha: "head-1".to_owned(),
            }
            .into());
        }
        Err(merge_when_ready::WaitingForChecks {
            head_sha: "head-1".to_owned(),
        }
        .into())
    }
}

#[tokio::test]
async fn disabled_auto_merge_and_behind_accept_durable_waiting_requests() {
    for (deferred_conflict, behind) in [(false, false), (true, false), (false, true), (true, true)] {
        let server = MockServer::start().await;
        let executor = Arc::new(AutoMergeDisabledExecutor {
            behind,
            ..Default::default()
        });
        let (state, _temp) =
            test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(executor.clone()));
        let product = create_test_product_with_repo(&state.work_db, "widget", Some("git@github.com:acme/widget.git"));
        let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "merge-widget");
        let pr_url = "https://github.com/acme/widget/pull/42";
        state
            .work_db
            .update_work_item(
                &chore.id,
                WorkItemPatch {
                    status: Some("in_review".into()),
                    pr_url: Some(pr_url.into()),
                    ..WorkItemPatch::default()
                },
            )
            .unwrap();
        if deferred_conflict {
            state
                .work_db
                .record_conflict_deferral(
                    boss_work_db::ConflictResolutionInsertInput::builder()
                        .product_id(product.id.clone())
                        .work_item_id(chore.id.clone())
                        .pr_url(pr_url)
                        .pr_number(42)
                        .head_branch("feature")
                        .base_branch("main")
                        .base_sha_at_trigger("base-1")
                        .head_sha_before("head-1")
                        .build(),
                )
                .unwrap();
        }
        let sink = make_session_sink();
        handle_merge_when_ready(
            dispatch_ctx(&state, &sink),
            FrontendRequest::MergeWhenReady {
                confirmed_revisions: vec![],
                work_item_id: chore.id.clone(),
            },
        )
        .await;
        let reply = tokio::time::timeout(Duration::from_secs(2), sink.next())
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(reply.payload, FrontendEvent::MergeWhenReadyAccepted { .. }));
        assert_eq!(executor.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        let WorkItem::Chore(task) = state.work_db.get_work_item(&chore.id).unwrap() else {
            panic!("expected a chore");
        };
        assert_eq!(task.status, TaskStatus::InReview);
        let intent = task.merge_intent.expect("accepted request is durable");
        assert!(intent.is_active());
        assert_eq!(intent.approved_head_sha.as_deref(), Some("head-1"));
        if behind {
            assert_eq!(intent.reason.as_deref(), Some("waiting_for_branch_update"));
            assert_eq!(
                intent.detail.as_deref(),
                Some("The approved branch needs an update from its base before merging.")
            );
        } else {
            assert_eq!(intent.reason.as_deref(), Some("waiting_for_checks"));
            assert_eq!(intent.detail.as_deref(), Some("Will merge when checks pass"));
        }
        assert_eq!(
            state.work_db.open_conflict_deferral(&chore.id).unwrap().is_some(),
            deferred_conflict
        );
    }
}

struct PushRestrictedExecutor;
#[async_trait::async_trait]
impl merge_when_ready::DirectMergeExecutor for PushRestrictedExecutor {
    async fn execute(&self, _: &str) -> anyhow::Result<merge_when_ready::DirectMergeSuccess> {
        Err(merge_when_ready::MergeFailure::PushRestriction {
            github_output: "GH013: repository rule violations".into(),
        }
        .into())
    }
    async fn disarm(&self, _: &str) -> anyhow::Result<()> {
        panic!("unused")
    }
}

#[tokio::test]
async fn typed_push_restriction_creates_attention_item() {
    let server = MockServer::start().await;
    let (state, _temp) =
        test_server_state_with_direct_executor(trunk_client_for(server.uri()), Some(Arc::new(PushRestrictedExecutor)));
    let product = create_test_product_with_repo(&state.work_db, "widget", Some("git@github.com:acme/widget.git"));
    let chore = create_test_chore_manual(&state.work_db, product.id.clone(), "merge-widget");
    state
        .work_db
        .update_work_item(
            &chore.id,
            WorkItemPatch {
                status: Some("in_review".into()),
                pr_url: Some("https://github.com/acme/widget/pull/42".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let sink = make_session_sink();
    handle_merge_when_ready(
        dispatch_ctx(&state, &sink),
        FrontendRequest::MergeWhenReady {
            confirmed_revisions: vec![],
            work_item_id: chore.id.clone(),
        },
    )
    .await;
    let reply = tokio::time::timeout(Duration::from_secs(2), sink.next())
        .await
        .unwrap()
        .unwrap();
    let FrontendEvent::WorkError { message } = reply.payload else {
        panic!("expected merge refusal")
    };
    assert!(!message.contains("GH013"), "raw output must stay off the card");
    let items = state.work_db.list_attention_items_for_work_item(&chore.id).unwrap();
    let item = items
        .iter()
        .find(|item| item.kind == boss_engine_runtime::merge_mechanism::PUSH_RESTRICTION_ATTENTION_KIND)
        .expect("push restriction attention");
    assert_eq!(
        item.title,
        boss_engine_runtime::merge_mechanism::PUSH_RESTRICTION_ATTENTION_TITLE
    );
    assert_eq!(
        item.body_markdown,
        boss_engine_runtime::merge_mechanism::render_push_restriction_attention_body(
            &product.name,
            &product.slug,
            "GH013: repository rule violations",
        )
    );
    assert!(item.body_markdown.contains("GH013"));
    assert!(item.body_markdown.contains("merge_mechanism=trunk_queue"));
    assert_plain_merge_message(&message);
}
