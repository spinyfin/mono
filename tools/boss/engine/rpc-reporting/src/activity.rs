//! `GetActivityFeed` RPC handler. The engine owns selection, grouping,
//! importance and wording; this is only the transport shim.

use super::*;

pub async fn handle_get_activity_feed(ctx: Dispatch, req: rpc::GetActivityFeed) -> RpcResult<replies::ActivityFeed> {
    let Dispatch { services, work_db, .. } = ctx;
    let rpc::GetActivityFeed {
        product,
        kinds,
        categories,
        importance,
        limit,
        cursor,
    } = req;

    if !services
        .feature_flags()
        .is_enabled(boss_feature_flags::ACTIVITY_FEED_FLAG)
    {
        anyhow::bail!("activity feed is disabled (`activity_feed` is off)");
    }

    let product_id = match product {
        Some(selector) => Some(work_db.resolve_product_selector(&selector)?),
        None => None,
    };

    let before = match cursor {
        Some(cursor) if cursor.epoch_id != boss_work_item_history::ACTIVITY_CURSOR_EPOCH => {
            anyhow::bail!("activity cursor is from a different ledger epoch; restart from the first page");
        }
        Some(cursor) => Some(cursor.seq),
        None => None,
    };

    let snapshot = work_db.activity_feed_snapshot(
        before,
        boss_work_db::ACTIVITY_SCAN_LIMIT,
        boss_work_db::ACTIVITY_CONTEXT_LIMIT,
    )?;
    let query = boss_protocol::ActivityFeedQuery {
        product_id,
        kinds,
        categories,
        importance,
        limit: limit.unwrap_or(50) as usize,
    };
    let mut feed = boss_work_item_history::build_activity_feed(&snapshot, &query);
    if services.feature_flags().is_enabled(&crate::ACTIVITY_ACTOR_PICTURES) {
        // The pictures are decoration: a failed read must not fail the feed.
        let ledger_ids: Vec<i64> = feed.events.iter().map(|event| event.ledger_id).collect();
        match work_db.activity_actor_facts(&snapshot, &ledger_ids) {
            Ok(facts) => boss_work_item_history::attach_activity_actors(&mut feed, &snapshot, &facts),
            Err(error) => tracing::warn!(?error, "activity feed: actor pictures omitted"),
        }
    }
    Ok(replies::ActivityFeed { feed: Box::new(feed) })
}

#[cfg(test)]
mod tests {
    use super::super::tests::{make_session_sink, test_services};
    use super::*;

    async fn run_activity_request(state: &Arc<TestServices>, req: FrontendRequest) -> FrontendEvent {
        let sink = make_session_sink();
        let ctx = Dispatch::builder()
            .services(state.clone())
            .work_db(state.work_db.clone())
            .sink(sink.clone())
            .request_id("req_activity")
            .session_id("sess_activity")
            .build();
        boss_rpc_handler_context::respond(ctx, (req).try_into().unwrap(), handle_get_activity_feed).await;
        sink.close();
        sink.next().await.expect("expected one response event").payload
    }

    #[tokio::test]
    async fn serves_the_feed_with_product_and_pr_events() {
        let (state, _dir) = test_services();
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                   VALUES ('p1', 'Mono', 'mono', 'active', '1790000000', '1790000000');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                   VALUES ('root', 'p1', 'chore', 'Activity target', 'todo',
                           '1790000000', '1790000000');
                 INSERT INTO task_status_audit
                   (id, work_item_id, property, old_value, new_value, actor, changed_at, basis)
                   VALUES (100, 'root', 'pr_url', NULL,
                           'https://github.com/example/repo/pull/1', 'engine',
                           '1790000100', 'test');",
            )
            .unwrap();
        let reply = run_activity_request(
            &state,
            FrontendRequest::GetActivityFeed {
                product: Some("mono".to_owned()),
                kinds: Vec::new(),
                categories: Vec::new(),
                importance: None,
                limit: None,
                cursor: None,
            },
        )
        .await;
        let FrontendEvent::ActivityFeed { feed } = reply else {
            panic!("expected ActivityFeed, got {reply:?}");
        };
        let opened = feed
            .events
            .iter()
            .find(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::PrOpened)
            .expect("PR opened event");
        assert_eq!(opened.product.slug, "mono");
        assert_eq!(opened.importance, boss_protocol::ActivityImportance::Key);
        assert_eq!(opened.event.title, "Pull request opened: PR #1");
    }

    #[tokio::test]
    async fn resolves_the_product_by_name() {
        let (state, _dir) = test_services();
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                   VALUES ('p1', 'Mono', 'mono', 'active', '1790000000', '1790000000');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                   VALUES ('root', 'p1', 'chore', 'Activity target', 'todo',
                           '1790000000', '1790000000');
                 INSERT INTO task_status_audit
                   (id, work_item_id, property, old_value, new_value, actor, changed_at, basis)
                   VALUES (100, 'root', 'pr_url', NULL,
                           'https://github.com/example/repo/pull/1', 'engine',
                           '1790000100', 'test');",
            )
            .unwrap();
        let reply = run_activity_request(
            &state,
            FrontendRequest::GetActivityFeed {
                product: Some("Mono".to_owned()),
                kinds: Vec::new(),
                categories: Vec::new(),
                importance: None,
                limit: None,
                cursor: None,
            },
        )
        .await;
        let FrontendEvent::ActivityFeed { feed } = reply else {
            panic!("expected ActivityFeed, got {reply:?}");
        };
        assert!(
            feed.events
                .iter()
                .any(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::PrOpened)
        );
    }

    #[tokio::test]
    async fn filters_the_feed_by_category() {
        let (state, _dir) = test_services();
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(
                "INSERT INTO products (id, name, slug, status, created_at, updated_at)
                   VALUES ('p1', 'Mono', 'mono', 'active', '1790000000', '1790000000');
                 INSERT INTO tasks (id, product_id, kind, name, status, created_at, updated_at)
                   VALUES ('root', 'p1', 'chore', 'Activity target', 'todo',
                           '1790000000', '1790000000');
                 INSERT INTO task_status_audit
                   (id, work_item_id, property, old_value, new_value, actor, changed_at, basis)
                   VALUES (100, 'root', 'pr_url', NULL,
                           'https://github.com/example/repo/pull/1', 'engine',
                           '1790000100', 'test');",
            )
            .unwrap();
        let request = |categories| FrontendRequest::GetActivityFeed {
            product: None,
            kinds: Vec::new(),
            categories,
            importance: None,
            limit: None,
            cursor: None,
        };
        let FrontendEvent::ActivityFeed { feed } =
            run_activity_request(&state, request(vec![boss_protocol::ActivityCategory::PullRequest])).await
        else {
            panic!("expected ActivityFeed");
        };
        assert!(
            feed.events
                .iter()
                .any(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::PrOpened)
        );
        let FrontendEvent::ActivityFeed { feed } =
            run_activity_request(&state, request(vec![boss_protocol::ActivityCategory::Merge])).await
        else {
            panic!("expected ActivityFeed");
        };
        assert!(
            feed.events.is_empty(),
            "a merge-only filter must exclude PR-opened events"
        );
    }

    #[tokio::test]
    async fn kill_switch_disables_activity_rpc() {
        let (state, _dir) = test_services();
        state
            .feature_flags()
            .set(boss_feature_flags::ACTIVITY_FEED_FLAG, false)
            .unwrap();
        let reply = run_activity_request(
            &state,
            FrontendRequest::GetActivityFeed {
                product: None,
                kinds: Vec::new(),
                categories: Vec::new(),
                importance: None,
                limit: None,
                cursor: None,
            },
        )
        .await;
        match reply {
            FrontendEvent::WorkError { message } => assert!(message.contains("activity_feed")),
            other => panic!("expected WorkError when kill switch is off, got {other:?}"),
        }
    }

    /// Move a just-started run and its Started audit row a minute into the past,
    /// so a replacement started now is unambiguously later.
    fn backdate_started_attempt(state: &Arc<TestServices>, work_item_id: &str, run_id: &str) {
        let conn = state.work_db.connect().unwrap();
        let now: i64 = conn
            .query_row("SELECT CAST(strftime('%s', 'now') AS INTEGER)", [], |row| row.get(0))
            .unwrap();
        let started_at = now - 60;
        conn.execute(
            "UPDATE work_runs SET created_at = ?2 WHERE id = ?1",
            rusqlite::params![run_id, started_at.to_string()],
        )
        .unwrap();
        conn.execute(
            "UPDATE task_status_audit SET changed_at = ?2
             WHERE work_item_id = ?1 AND property = 'status' AND basis = ?3",
            rusqlite::params![
                work_item_id,
                started_at.to_string(),
                boss_engine_storage_values::work_item_history::START_EXECUTION_RUN_BASIS
            ],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn started_work_ignores_a_run_cancelled_before_launch() {
        let (state, _dir) = test_services();
        let product = boss_work_db_test_support::create_test_product(&state.work_db);
        let chore = boss_work_db_test_support::create_test_chore(&state.work_db, &product.id, "Deferred");
        let execution = boss_work_db_test_support::create_ready_chore_execution(&state.work_db, chore.id.clone());
        let start = || {
            state
                .work_db
                .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
                .unwrap()
                .1
                .id
        };
        let cancelled = start();
        backdate_started_attempt(&state, &chore.id, &cancelled);
        let wait = boss_work_db::DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        state.work_db.defer_provider_launch(&execution.id, &wait).unwrap();
        let launched = start();
        let request = FrontendRequest::GetActivityFeed {
            product: Some(product.slug.clone()),
            kinds: Vec::new(),
            categories: Vec::new(),
            importance: None,
            limit: None,
            cursor: None,
        };
        let FrontendEvent::ActivityFeed { feed } = run_activity_request(&state, request).await else {
            panic!("expected ActivityFeed");
        };
        let run_ids: Vec<&str> = feed
            .events
            .iter()
            .filter(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::WorkItemStarted)
            .flat_map(|event| &event.actors)
            .filter_map(|actor| actor.run.as_ref().map(|run| run.run_id.as_str()))
            .collect();
        assert!(
            run_ids.contains(&launched.as_str()),
            "started work shows the launched run: {run_ids:?}"
        );
        assert!(
            !run_ids.contains(&cancelled.as_str()),
            "started work skips the cancelled run: {run_ids:?}"
        );
    }

    #[tokio::test]
    async fn pull_request_actor_uses_the_run_that_reached_the_worker() {
        let (state, _dir) = test_services();
        let product = boss_work_db_test_support::create_test_product(&state.work_db);
        let chore = boss_work_db_test_support::create_test_chore(&state.work_db, &product.id, "Deferred PR");
        let execution = boss_work_db_test_support::create_ready_chore_execution(&state.work_db, chore.id.clone());
        let start = || {
            state
                .work_db
                .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
                .unwrap()
                .1
                .id
        };
        let cancelled = start();
        let wait = boss_work_db::DriverAllocationWait::builder()
            .drivers(vec!["claude".to_owned()])
            .until_epoch_s(2_000_000_000)
            .build();
        state.work_db.defer_provider_launch(&execution.id, &wait).unwrap();
        let launched = start();
        state
            .work_db
            .record_launch_evidence(
                &boss_work_db::LaunchEvidenceInput::builder()
                    .execution_id(&execution.id)
                    .driver("claude")
                    .model("test-model")
                    .prompt("prompt")
                    .applications(&boss_work_db::TreatmentApplications::new())
                    .transport("local")
                    .build(),
            )
            .unwrap();
        let pr_url = "https://github.com/example/repo/pull/7";
        state
            .work_db
            .connect()
            .unwrap()
            .execute_batch(&format!(
                "UPDATE work_executions SET pr_url = '{pr_url}' WHERE id = '{}';
                 INSERT INTO task_status_audit (work_item_id, property, new_value, actor, changed_at, basis)
                 VALUES ('{}', 'pr_url', '{pr_url}', 'engine', '2000000000', 'test');",
                execution.id, chore.id,
            ))
            .unwrap();
        let request = FrontendRequest::GetActivityFeed {
            product: Some(product.slug.clone()),
            kinds: Vec::new(),
            categories: Vec::new(),
            importance: None,
            limit: None,
            cursor: None,
        };
        let FrontendEvent::ActivityFeed { feed } = run_activity_request(&state, request).await else {
            panic!("expected ActivityFeed");
        };
        let opened = feed
            .events
            .iter()
            .find(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::PrOpened)
            .expect("PR opened event");
        let [actor] = opened.actors.as_slice() else {
            panic!("one authoring actor, got {:?}", opened.actors);
        };
        let run = actor.run.as_ref().expect("actor opens a transcript");
        assert_eq!(run.run_id, launched);
        assert_ne!(run.run_id, cancelled);
    }

    /// The actor names on the started entry after `requester` asks for an
    /// explicit start and the run starts. `defer_first` puts the first launch
    /// back in the queue before it reaches a worker.
    async fn starters_after_explicit_start(requester: &str, defer_first: bool) -> Vec<(String, String)> {
        let (state, _dir) = test_services();
        let product = boss_work_db_test_support::create_test_product(&state.work_db);
        let chore = boss_work_db_test_support::create_test_chore(&state.work_db, &product.id, "Asked for");
        let execution = state
            .work_db
            .request_execution(
                boss_protocol::RequestExecutionInput::builder()
                    .work_item_id(chore.id.clone())
                    .explicit_start(true)
                    .audit_actor(requester)
                    .build(),
            )
            .unwrap();
        let start = || {
            state
                .work_db
                .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
                .unwrap()
                .1
                .id
        };
        let first = start();
        if defer_first {
            backdate_started_attempt(&state, &chore.id, &first);
            let wait = boss_work_db::DriverAllocationWait::builder()
                .drivers(vec!["claude".to_owned()])
                .until_epoch_s(2_000_000_000)
                .build();
            state.work_db.defer_provider_launch(&execution.id, &wait).unwrap();
            start();
        }
        let request = FrontendRequest::GetActivityFeed {
            product: Some(product.slug.clone()),
            kinds: Vec::new(),
            categories: Vec::new(),
            importance: None,
            limit: None,
            cursor: None,
        };
        let FrontendEvent::ActivityFeed { feed } = run_activity_request(&state, request).await else {
            panic!("expected ActivityFeed");
        };
        feed.events
            .into_iter()
            .find(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::WorkItemStarted)
            .expect("started work")
            .actors
            .into_iter()
            .map(|actor| (actor.name, actor.role))
            .collect()
    }

    #[tokio::test]
    async fn a_coordinator_that_asked_for_a_start_is_shown_with_the_worker() {
        for (requester, role) in [
            (boss_protocol::LAST_STATUS_ACTOR_BOSS, "started it as the coordinator"),
            (
                boss_protocol::StatusActor::BgCoordinator.as_str(),
                "started it as the background coordinator",
            ),
        ] {
            for defer_first in [false, true] {
                let actors = starters_after_explicit_start(requester, defer_first).await;
                let [coordinator, worker] = actors.as_slice() else {
                    panic!("coordinator and worker, got {actors:?}");
                };
                assert_eq!((coordinator.0.as_str(), coordinator.1.as_str()), ("Picard", role));
                assert_eq!(worker.1, "did the work");
            }
        }
    }

    #[tokio::test]
    async fn a_person_who_asked_for_a_start_adds_no_coordinator() {
        let actors = starters_after_explicit_start(boss_protocol::LAST_STATUS_ACTOR_HUMAN, false).await;
        let [worker] = actors.as_slice() else {
            panic!("the worker alone, got {actors:?}");
        };
        assert_eq!(worker.1, "did the work");
    }

    #[tokio::test]
    async fn actor_pictures_follow_the_kill_switch() {
        let (state, _dir) = test_services();
        let product = boss_work_db_test_support::create_test_product(&state.work_db);
        let chore = boss_work_db_test_support::create_test_chore(&state.work_db, &product.id, "Actors");
        let execution = boss_work_db_test_support::create_ready_chore_execution(&state.work_db, chore.id.clone());
        state
            .work_db
            .start_execution_run(&execution.id, "worker-1", "repo-1", "lease-1", "ws-1", "/tmp/ws")
            .unwrap();
        let request = || FrontendRequest::GetActivityFeed {
            product: Some(product.slug.clone()),
            kinds: Vec::new(),
            categories: Vec::new(),
            importance: None,
            limit: None,
            cursor: None,
        };
        let FrontendEvent::ActivityFeed { feed } = run_activity_request(&state, request()).await else {
            panic!("expected ActivityFeed");
        };
        let started = feed
            .events
            .iter()
            .find(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::WorkItemStarted)
            .expect("started work");
        assert!(
            !started.actors.is_empty(),
            "pictures on when the kill switch is on, got {:?}",
            started.actors
        );

        state
            .feature_flags()
            .set(crate::ACTIVITY_ACTOR_PICTURES.name, false)
            .unwrap();
        let FrontendEvent::ActivityFeed { feed } = run_activity_request(&state, request()).await else {
            panic!("expected ActivityFeed");
        };
        let started = feed
            .events
            .iter()
            .find(|event| event.event.kind == boss_protocol::WorkItemHistoryEventKind::WorkItemStarted)
            .expect("started work");
        assert!(started.actors.is_empty(), "pictures off when the kill switch is off");
    }
}
