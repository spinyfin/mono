use super::*;

async fn delayed_reveal_response(visible: bool) {
    let (server, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server.work_db, "delayed reveal");
    let task = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "target card");
    let sink = make_session_sink();
    server.register_app_session("app".into(), sink.clone()).await;
    let sender = server.clone();
    let id = task.id.clone();
    let reveal = tokio::spawn(async move { sender.reveal_work_item(&id).await });
    let envelope = sink.next().await.expect("reveal request");
    let FrontendEvent::EngineRequest { request_id, request } = envelope.payload else {
        panic!("expected engine request");
    };
    let EngineToAppRequest::RevealWorkItem(input) = request else {
        panic!("expected reveal request");
    };
    assert_eq!(input.work_item_id, task.id);
    assert_eq!(input.product_id, product.id);

    // Model the app's deferred tree arriving just before its first deadline,
    // followed by almost the full, freshly armed viewport confirmation budget.
    tokio::time::sleep(Duration::from_millis(2800)).await;
    assert!(!reveal.is_finished(), "tree wait must remain pending");
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!reveal.is_finished(), "transport must outlive both app phases");
    let reason = format!(
        "could not reveal {}: target card did not become visible in the board viewport",
        task.id
    );
    let response = EngineToAppResponse::RevealWorkItem {
        result: if visible {
            Ok(boss_protocol::RevealWorkItemResult::default())
        } else {
            Err(EngineToAppError::Internal {
                message: reason.clone(),
            })
        },
    };
    server.deliver_app_response("app", &request_id, response).await;
    let result = reveal.await.expect("reveal task");
    if visible {
        assert_eq!(result.expect("late app confirmation must succeed"), task.id);
    } else {
        assert!(
            matches!(result, Err(pane_ops::RevealItemError::App(EngineToAppError::Internal { message })) if message == reason)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn reveal_accepts_confirmation_after_five_seconds() {
    delayed_reveal_response(true).await;
}

#[tokio::test(start_paused = true)]
async fn reveal_preserves_named_visibility_failure_after_five_seconds() {
    delayed_reveal_response(false).await;
}

/// Clicking a work-item link inside the coordinator chat panel sends
/// `FrontendRequest::RevealWorkItem` on the app's own registered connection.
/// The engine must admit the registered app session and must not deadlock its
/// connection read loop while awaiting the app's own `EngineResponse`.
#[tokio::test]
async fn app_session_can_send_reveal_work_item_over_its_own_connection() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let (server, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server.work_db, "chat reveal");
    let task = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "linked card");
    let short_id = boss_protocol::short_id_wire_form(task.short_id.expect("task short_id"));

    let (engine_side, app_side) = tokio::net::UnixStream::pair().expect("socket pair");
    let conn = tokio::spawn(handle_frontend_connection(engine_side, server.clone(), None));
    let (read_half, mut writer) = app_side.into_split();
    let mut reader = BufReader::new(read_half);

    async fn write_req(writer: &mut tokio::net::unix::OwnedWriteHalf, id: &str, payload: serde_json::Value) {
        let line = serde_json::to_string(&serde_json::json!({
            "request_id": id,
            "payload": payload,
        }))
        .unwrap();
        writer.write_all(line.as_bytes()).await.unwrap();
        writer.write_all(b"\n").await.unwrap();
        writer.flush().await.unwrap();
    }

    write_req(
        &mut writer,
        "reg-1",
        serde_json::json!({"type": "register_app_session"}),
    )
    .await;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
        if frame["payload"]["type"] == "app_session_registered" {
            break;
        }
    }

    // Report selected product the way the app does after registration. Bare
    // short-id reveal must not depend on this report.
    write_req(
        &mut writer,
        "sel-1",
        serde_json::json!({"type": "report_selected_product", "product_id": product.id}),
    )
    .await;

    // Pin a trust root that does not match `peer_pid: None` to prove the
    // registered app session itself is admitted even without pid ancestry.
    server.set_boss_pid(999_999);

    write_req(
        &mut writer,
        "reveal-1",
        serde_json::json!({"type": "reveal_work_item", "id": short_id}),
    )
    .await;

    // The engine sends `EngineRequest::RevealWorkItem` back over this same
    // connection; reply with `EngineResponse` and expect `WorkItemRevealed`.
    let engine_req_id = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if frame["payload"]["type"] == "engine_request" && frame["payload"]["request"]["kind"] == "reveal_work_item"
            {
                assert_eq!(frame["payload"]["request"]["work_item_id"], task.id);
                assert_eq!(frame["payload"]["request"]["product_id"], product.id);
                return frame["payload"]["request_id"].as_str().unwrap().to_owned();
            }
        }
    })
    .await
    .expect("engine must send RevealWorkItem request promptly");

    write_req(
        &mut writer,
        "eng-resp-1",
        serde_json::to_value(FrontendRequest::EngineResponse {
            request_id: engine_req_id,
            response: EngineToAppResponse::RevealWorkItem {
                result: Ok(boss_protocol::RevealWorkItemResult::default()),
            },
        })
        .unwrap(),
    )
    .await;

    let revealed_id = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
            if frame["request_id"] == "reveal-1" {
                assert_eq!(
                    frame["payload"]["type"], "work_item_revealed",
                    "unexpected reveal reply: {frame}"
                );
                return frame["payload"]["id"].as_str().unwrap().to_owned();
            }
        }
    })
    .await
    .expect("RevealWorkItem reply must arrive promptly without deadlocking the connection");

    assert_eq!(revealed_id, task.id);
    drop(writer);
    drop(reader);
    let _ = conn.await;
}

#[tokio::test]
async fn reveal_deleted_work_item_fails_fast_with_specific_message_without_contacting_app() {
    let (server, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server.work_db, "Boss");
    let chore = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Removed chore");
    let short_id = chore.short_id.expect("chore short_id");
    let bare = boss_protocol::short_id_wire_form(short_id);
    let qualified = format!("{}/{bare}", product.slug);
    server.work_db.delete_work_item(&chore.id).expect("soft-delete chore");

    let sink = make_session_sink();
    server.register_app_session("app".into(), sink.clone()).await;

    for selector in [&qualified, &bare, &chore.id] {
        let err = server
            .reveal_work_item(selector)
            .await
            .expect_err("deleted item must fail reveal immediately");
        let msg = err.to_string();
        assert!(
            msg.contains("deleted") && msg.contains("Removed chore"),
            "expected specific deleted message for {selector}, got: {msg}"
        );
        assert!(
            !msg.contains("work tree did not arrive") && !msg.contains("Internal {"),
            "must never surface timeout or Rust Debug wrapper, got: {msg}"
        );
    }
    assert!(
        sink.queue.lock().unwrap().pop_front().is_none(),
        "deleted item must fail before sending any RevealWorkItem RPC to the app"
    );
}

#[tokio::test]
async fn reveal_archived_item_and_orphaned_folded_revision_fail_fast_with_specific_messages() {
    let (server, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server.work_db, "Boss");
    let archived = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Archived chore");
    let parent = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Archived parent");
    let revision = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Done revision");
    {
        let conn = server.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
            rusqlite::params![archived.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'archived' WHERE id = ?1",
            rusqlite::params![parent.id],
        )
        .unwrap();
        conn.execute(
            "UPDATE tasks SET kind = 'revision', status = 'done', parent_task_id = ?2 WHERE id = ?1",
            rusqlite::params![revision.id, parent.id],
        )
        .unwrap();
    }

    let sink = make_session_sink();
    server.register_app_session("app".into(), sink.clone()).await;

    let archived_msg = server
        .reveal_work_item(&archived.id)
        .await
        .expect_err("archived leaf item is not on the board")
        .to_string();
    assert!(
        archived_msg.contains("archived") && archived_msg.contains("Archived chore"),
        "got: {archived_msg}"
    );

    let revision_msg = server
        .reveal_work_item(&revision.id)
        .await
        .expect_err("folded revision with archived parent has no host card")
        .to_string();
    assert!(
        revision_msg.contains("parent task is archived") && revision_msg.contains("Done revision"),
        "got: {revision_msg}"
    );

    let app_err = pane_ops::RevealItemError::App(EngineToAppError::Internal {
        message: "Card is not visible on the current board.".to_owned(),
    })
    .to_string();
    assert_eq!(app_err, "Card is not visible on the current board.");
    assert!(
        sink.queue.lock().unwrap().pop_front().is_none(),
        "non-board items must fail before contacting the app"
    );
}

#[tokio::test]
async fn reveal_showability_switch_restores_app_delivery_for_archived_and_folded_items() {
    let (server, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&server.work_db, "Reveal switch");
    let root = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Root");
    let middle = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Middle");
    let leaf = boss_engine_runtime::test_support::create_test_chore(&server.work_db, &product.id, "Leaf");
    {
        let conn = server.work_db.connect().unwrap();
        conn.execute("UPDATE tasks SET status = 'archived' WHERE id = ?1", [&root.id])
            .unwrap();
        for (child, parent) in [(&middle.id, &root.id), (&leaf.id, &middle.id)] {
            conn.execute(
                "UPDATE tasks SET kind = 'revision', status = 'done', parent_task_id = ?2 WHERE id = ?1",
                rusqlite::params![child, parent],
            )
            .unwrap();
        }
    }
    assert!(server.feature_flags.is_enabled("reveal_board_showability"));
    let error = server.reveal_work_item(&leaf.id).await.unwrap_err().to_string();
    assert!(error.contains("parent task is archived"), "{error}");
    {
        let conn = server.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET deleted_at = '2026-12-01T00:00:00Z' WHERE id = ?1",
            [&root.id],
        )
        .unwrap();
    }
    let error = server.reveal_work_item(&leaf.id).await.unwrap_err().to_string();
    assert!(error.contains("parent task was deleted"), "{error}");
    {
        let conn = server.work_db.connect().unwrap();
        conn.execute("UPDATE products SET status = 'archived' WHERE id = ?1", [&product.id])
            .unwrap();
    }
    assert!(
        server
            .reveal_work_item(&product.id)
            .await
            .unwrap_err()
            .to_string()
            .contains("archived")
    );
    server.feature_flags.set("reveal_board_showability", false).unwrap();
    let sink = make_session_sink();
    server.register_app_session("app".into(), sink.clone()).await;
    for id in [&product.id, &root.id, &leaf.id] {
        let sender = server.clone();
        let requested = id.clone();
        let reveal = tokio::spawn(async move { sender.reveal_work_item(&requested).await });
        let envelope = sink.next().await.expect("switch off must deliver to app");
        let FrontendEvent::EngineRequest { request_id, .. } = envelope.payload else {
            panic!("expected app request")
        };
        server
            .deliver_app_response(
                "app",
                &request_id,
                EngineToAppResponse::RevealWorkItem {
                    result: Ok(boss_protocol::RevealWorkItemResult::default()),
                },
            )
            .await;
        assert_eq!(reveal.await.unwrap().unwrap(), *id);
    }
}
