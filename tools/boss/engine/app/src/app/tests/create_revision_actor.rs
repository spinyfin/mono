//! `CreateRevision` records the caller's actor (not `engine`) on the new
//! revision's ledger insert row, via the real RPC handler.

use super::*;
use crate::app::work_items;
use boss_engine_runtime::test_support::{create_test_chore, create_test_product};
use boss_protocol::CreateRevisionInput;
use boss_work_db::{FakePrStateChecker, PrOpenState};
use rusqlite::params;

#[tokio::test]
async fn create_revision_handler_records_the_callers_actor_on_the_insert_row() {
    let (state, _dir) =
        test_server_state_with_pr_state_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
    let db = &state.work_db;
    let product = create_test_product(db);
    let parent = create_test_chore(db, product.id, "Parent");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2 WHERE id = ?1",
            params![parent.id, "https://github.com/spinyfin/mono/pull/42"],
        )
        .unwrap();

    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-1")
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    work_items::handle_create_revision(
        ctx,
        FrontendRequest::CreateRevision {
            input: CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .description("Human-filed revision")
                .build(),
        },
    )
    .await;

    let conn = db.connect().unwrap();
    let revision_id: String = conn
        .query_row(
            "SELECT id FROM tasks WHERE kind = 'revision' AND description = 'Human-filed revision'",
            [],
            |r| r.get(0),
        )
        .expect("handler must create the revision");
    let (basis, actor): (String, String) = conn
        .query_row(
            "SELECT basis, actor FROM task_status_audit
             WHERE work_item_id = ?1 AND property = 'status' AND old_value IS NULL
             ORDER BY id ASC LIMIT 1",
            [&revision_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        basis,
        "insert_revision_in_tx rpc:create_revision peer=socket_client pid=unknown session=session-test request=req-1"
    );
    assert_eq!(actor, boss_protocol::LAST_STATUS_ACTOR_HUMAN);
    let flags: Vec<(String, Option<String>)> = conn
        .prepare(
            "SELECT property, new_value FROM task_status_audit
             WHERE work_item_id = ?1 AND property IN ('autostart', 'deferred') AND old_value IS NULL
             ORDER BY property",
        )
        .unwrap()
        .query_map([&revision_id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(
        flags,
        [
            ("autostart".into(), Some("1".into())),
            ("deferred".into(), Some("0".into())),
        ]
    );
}

#[tokio::test]
async fn create_revision_handler_inherits_critical_for_worker_and_refuses_explicit_critical() {
    let (state, _dir) =
        test_server_state_with_pr_state_checker(Arc::new(FakePrStateChecker::always(PrOpenState::Open)));
    let db = &state.work_db;
    let product = create_test_product(db);
    let parent = create_test_chore(db, product.id, "Critical Parent");
    db.connect()
        .unwrap()
        .execute(
            "UPDATE tasks SET status = 'in_review', pr_url = ?2, priority = 'critical', critical_set_by = 'human', critical_set_at = '2026-10-29T00:00:00Z' WHERE id = ?1",
            params![parent.id, "https://github.com/spinyfin/mono/pull/43"],
        )
        .unwrap();

    // Register a worker pane pid so `resolve_write_actor` classifies it as a worker.
    let worker_pid = std::process::id() as libc::pid_t;
    state.worker_registry.register(worker_pid, "exec_test_worker");
    assert!(state.classify_peer(Some(worker_pid)).is_worker());

    // 1. Worker calling `CreateRevision` without explicit priority inherits `critical`.
    let sink = make_session_sink();
    let ctx = Dispatch::builder()
        .server_state(state.clone())
        .work_db(db.clone())
        .sink(sink.clone())
        .session_id("session-test")
        .request_id("req-inherit")
        .peer_pid(worker_pid)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    work_items::handle_create_revision(
        ctx,
        FrontendRequest::CreateRevision {
            input: CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .description("Worker-filed inherited revision")
                .build(),
        },
    )
    .await;

    let inherited_priority: String = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT priority FROM tasks WHERE kind = 'revision' AND description = 'Worker-filed inherited revision'",
            [],
            |r| r.get(0),
        )
        .expect("worker create-revision without --priority must succeed and inherit critical");
    assert_eq!(inherited_priority, "critical");

    // 2. Worker calling `CreateRevision` with explicit `--priority critical` is refused.
    let sink_refuse = make_session_sink();
    let ctx_refuse = Dispatch::builder()
        .server_state(state.clone())
        .work_db(db.clone())
        .sink(sink_refuse.clone())
        .session_id("session-test")
        .request_id("req-refuse")
        .peer_pid(worker_pid)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build();
    work_items::handle_create_revision(
        ctx_refuse,
        FrontendRequest::CreateRevision {
            input: CreateRevisionInput::builder()
                .parent_task_id(&parent.id)
                .description("Worker-filed explicit critical")
                .priority("critical")
                .build(),
        },
    )
    .await;

    let refused_count: i64 = db
        .connect()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE kind = 'revision' AND description = 'Worker-filed explicit critical'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(refused_count, 0, "worker explicit critical must be refused");
}
