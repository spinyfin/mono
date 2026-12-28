//! `GetActivityFeed` RPC handler. The engine owns selection, grouping,
//! importance and wording; this is only the transport shim.

use super::*;

pub async fn handle_get_activity_feed(ctx: Dispatch, req: FrontendRequest) {
    let Dispatch {
        services,
        work_db,
        sink,
        request_id,
        ..
    } = ctx;
    let FrontendRequest::GetActivityFeed {
        product,
        kinds,
        importance,
        limit,
        cursor,
    } = req
    else {
        unreachable!()
    };

    if !services
        .feature_flags()
        .is_enabled(boss_feature_flags::ACTIVITY_FEED_FLAG)
    {
        return send_work_error(&sink, &request_id, "activity feed is disabled (`activity_feed` is off)");
    }

    let product_id = match product {
        Some(selector) => match work_db.resolve_product_selector(&selector) {
            Ok(id) => Some(id),
            Err(err) => return send_work_error(&sink, &request_id, &err),
        },
        None => None,
    };

    let before = match cursor {
        Some(cursor) if cursor.epoch_id != boss_work_item_history::ACTIVITY_CURSOR_EPOCH => {
            return send_work_error(
                &sink,
                &request_id,
                "activity cursor is from a different ledger epoch; restart from the first page",
            );
        }
        Some(cursor) => Some(cursor.seq),
        None => None,
    };

    let snapshot = match work_db.activity_feed_snapshot(
        before,
        boss_work_db::ACTIVITY_SCAN_LIMIT,
        boss_work_db::ACTIVITY_CONTEXT_LIMIT,
    ) {
        Ok(snapshot) => snapshot,
        Err(err) => return send_work_error(&sink, &request_id, &err),
    };
    let query = boss_protocol::ActivityFeedQuery {
        product_id,
        kinds,
        importance,
        limit: limit.unwrap_or(50) as usize,
    };
    let feed = boss_work_item_history::build_activity_feed(&snapshot, &query);
    send_response(&sink, &request_id, FrontendEvent::ActivityFeed { feed: Box::new(feed) });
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
        handle_get_activity_feed(ctx, req).await;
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
}
