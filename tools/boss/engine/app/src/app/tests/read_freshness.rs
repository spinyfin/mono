use super::*;

#[tokio::test]
async fn execution_history_uses_its_admitted_connection() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "history");
    let task = create_test_chore_manual(&state.work_db, product.id.clone(), "history");
    let execution = state
        .work_db
        .create_execution(
            boss_work_db::CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Ready)
                .build(),
        )
        .unwrap();
    let sink = make_session_sink();
    let ctx = context(&state, &sink, "history");
    let db = state.work_db.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _connection = db.connect().unwrap();
        locked_tx.send(()).unwrap();
        // A broken handler eventually returns instead of deadlocking the
        // suite. Assert ordering, not a machine-dependent latency threshold.
        release_rx.recv_timeout(Duration::from_secs(5)).is_ok()
    });
    locked_rx.recv().unwrap();
    let started = Instant::now();
    dispatch::dispatch_request(
        ctx,
        FrontendRequest::ListExecutions {
            work_item_id: Some(task.id.clone()),
            include_revision_chain: true,
        },
        true,
    )
    .await;
    let elapsed = started.elapsed();
    let reply = sink.next().await.unwrap();
    let _ = release_tx.send(());
    assert!(
        holder.join().unwrap(),
        "History must reply before the shared connection is released"
    );
    eprintln!("execution history while shared connection remains held: {elapsed:?}");
    assert_eq!(reply.request_id.as_deref(), Some("history"));
    assert!(
        matches!(reply.payload, FrontendEvent::ExecutionsList { work_item_id: Some(id), executions } if id == task.id && executions.len() == 1 && executions[0].id == execution.id)
    );
}

#[tokio::test]
async fn newer_domain_failures_do_not_replace_successful_snapshots() {
    use boss_protocol::{DesignDocContent, DesignDocTreeState};
    let failures = [
        FrontendEvent::OperatorQuestionError {
            error: boss_protocol::OperatorQuestionError::NotFound,
        },
        FrontendEvent::ProductDesignDocContent {
            repo_remote_url: "repo".into(),
            path: "doc.md".into(),
            git_ref: "main".into(),
            content: DesignDocContent::Failed {
                reason: "offline".into(),
                retryable: true,
            },
        },
        FrontendEvent::ProductDesignDocsList {
            product_id: "product".into(),
            state: DesignDocTreeState::Unreachable {
                repo_remote_url: "repo".into(),
                reason: "offline".into(),
            },
        },
        FrontendEvent::ProductDesignDocsList {
            product_id: "product".into(),
            state: DesignDocTreeState::RateLimited {
                repo_remote_url: "repo".into(),
                reason: "limited".into(),
            },
        },
        FrontendEvent::ExecutionTranscriptUnavailable {
            execution_id: "execution".into(),
            run_id: None,
            reason: "missing".into(),
        },
    ];
    for failure in failures {
        let sink = make_session_sink();
        {
            let mut reads = sink.view_reads.lock().unwrap();
            reads.begin("old", "view".into());
            reads.begin("new", "view".into());
        }
        let expected_failure = serde_json::to_value(&failure).unwrap();
        send_response(&sink, "new", failure);
        let newer = sink.next().await.unwrap();
        assert_eq!(newer.request_id.as_deref(), Some("new"));
        assert_eq!(serde_json::to_value(newer.payload).unwrap(), expected_failure);
        // Snapshot contents are opaque to the ledger; this sentinel must survive.
        send_response(&sink, "old", FrontendEvent::ProductsList { products: vec![] });
        let older = sink.next().await.unwrap();
        assert_eq!(older.request_id.as_deref(), Some("old"));
        assert!(matches!(older.payload, FrontendEvent::ProductsList { .. }));
    }
}

fn context(state: &Arc<ServerState>, sink: &Arc<SessionSink>, id: &str) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(Arc::new(state.work_db.query_connection().unwrap()))
        .sink(sink.clone())
        .session_id("lists")
        .request_id(id)
        .recv_instant(Instant::now())
        .decode_ms(0.0)
        .build()
}

#[tokio::test]
async fn overtaken_product_list_replies_with_latest_rows_and_original_correlation() {
    let (state, _dir) = test_server_state();
    let sink = make_session_sink();
    let request = FrontendRequest::ListProducts;
    // Pause the older handler at its read/enqueue boundary. The newer handler
    // runs completely while that captured pre-mutation snapshot is held.
    sink.view_reads
        .lock()
        .unwrap()
        .begin("old", read_admission::key(&request));
    let old = state.work_db.list_products().unwrap();
    let added = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "added");
    dispatch::dispatch_request(context(&state, &sink, "new"), request, true).await;
    let newer = sink.next().await.unwrap();
    assert_eq!(newer.request_id.as_deref(), Some("new"));
    send_response(&sink, "old", FrontendEvent::ProductsList { products: old });
    let older = sink.next().await.unwrap();
    assert_eq!(older.request_id.as_deref(), Some("old"));
    for reply in [newer, older] {
        let FrontendEvent::ProductsList { products } = reply.payload else {
            panic!("expected products")
        };
        assert!(products.iter().any(|product| product.id == added.id));
    }
}

#[tokio::test]
async fn writable_bulk_read_handlers_do_not_reserve_the_writer() {
    let (state, _dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "reads");
    let writer = state.work_db.query_connection().unwrap();
    writer.connect().unwrap().execute_batch("BEGIN IMMEDIATE").unwrap();
    let sink = make_session_sink();
    for (id, request) in [
        ("products", FrontendRequest::ListProducts),
        (
            "projects",
            FrontendRequest::ListProjects {
                product_id: product.id.clone(),
                dep_filter: None,
            },
        ),
        (
            "ideas",
            FrontendRequest::ListIdeas {
                product_id: product.id.clone(),
                status: None,
            },
        ),
    ] {
        let ctx = context(&state, &sink, id);
        ctx.work_db.connect().unwrap().busy_timeout(Duration::ZERO).unwrap();
        match request {
            r @ FrontendRequest::ListProducts => products::handle_list_products(ctx.into_catalog(), r).await,
            r @ FrontendRequest::ListProjects { .. } => projects::handle_list_projects(ctx.into_catalog(), r).await,
            r @ FrontendRequest::ListIdeas { .. } => ideas::handle_list_ideas(ctx.into_catalog(), r).await,
            _ => unreachable!(),
        }
        let reply = sink.next().await.unwrap();
        assert_eq!(reply.request_id.as_deref(), Some(id));
        assert!(
            !matches!(
                reply.payload,
                FrontendEvent::WorkError { .. } | FrontendEvent::Error { .. }
            ),
            "{reply:?}"
        );
    }
    writer.connect().unwrap().execute_batch("ROLLBACK").unwrap();
}

#[tokio::test]
async fn execution_transcript_resolves_specific_run_when_execution_has_multiple_runs() {
    let (state, dir) = test_server_state();
    let product = boss_engine_runtime::test_support::create_test_product_named(&state.work_db, "transcript-runs");
    let task = create_test_chore_manual(&state.work_db, product.id.clone(), "multi-run task");
    let execution = state
        .work_db
        .create_execution(
            boss_work_db::CreateExecutionInput::builder()
                .work_item_id(task.id.clone())
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();

    let first_path = dir.path().join("run-first.jsonl");
    let second_path = dir.path().join("run-second.jsonl");
    std::fs::write(
        &first_path,
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"First attempt output"}]}}"#,
    )
    .unwrap();
    std::fs::write(
        &second_path,
        r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Second attempt output"}]}}"#,
    )
    .unwrap();

    let first_run = state
        .work_db
        .create_run(
            boss_work_db::CreateRunInput::builder()
                .execution_id(execution.id.clone())
                .agent_id("agent-1")
                .status("failed")
                .transcript_path(first_path.to_string_lossy().to_string())
                .started_at("1790000100")
                .finished_at("1790000200")
                .build(),
        )
        .unwrap();
    let second_run = state
        .work_db
        .create_run(
            boss_work_db::CreateRunInput::builder()
                .execution_id(execution.id.clone())
                .agent_id("agent-2")
                .status("succeeded")
                .transcript_path(second_path.to_string_lossy().to_string())
                .started_at("1790000300")
                .finished_at("1790000400")
                .build(),
        )
        .unwrap();

    let sink = make_session_sink();
    // Requesting the first (failed) run by run_id returns its own transcript, not the preferred second run's.
    executions::handle_execution_transcript(
        context(&state, &sink, "req-first"),
        FrontendRequest::ExecutionTranscript {
            execution_id: execution.id.clone(),
            run_id: Some(first_run.id.clone()),
        },
    )
    .await;
    let first_reply = sink.next().await.unwrap();
    match first_reply.payload {
        FrontendEvent::ExecutionTranscriptResult {
            execution_id,
            run_id,
            segments,
            ..
        } => {
            assert_eq!(execution_id, execution.id);
            assert_eq!(run_id.as_deref(), Some(first_run.id.as_str()));
            assert!(
                segments.iter().any(|s| s.markdown.contains("First attempt output")),
                "expected first run transcript, got {segments:?}"
            );
            assert!(!segments.iter().any(|s| s.markdown.contains("Second attempt output")));
        }
        other => panic!("expected ExecutionTranscriptResult for first run, got {other:?}"),
    }

    // Requesting the second run by run_id returns the second transcript.
    executions::handle_execution_transcript(
        context(&state, &sink, "req-second"),
        FrontendRequest::ExecutionTranscript {
            execution_id: execution.id.clone(),
            run_id: Some(second_run.id.clone()),
        },
    )
    .await;
    let second_reply = sink.next().await.unwrap();
    match second_reply.payload {
        FrontendEvent::ExecutionTranscriptResult { run_id, segments, .. } => {
            assert_eq!(run_id.as_deref(), Some(second_run.id.as_str()));
            assert!(segments.iter().any(|s| s.markdown.contains("Second attempt output")));
        }
        other => panic!("expected ExecutionTranscriptResult for second run, got {other:?}"),
    }

    // Callers that omit run_id keep execution-level resolution (picking the non-failed second run).
    executions::handle_execution_transcript(
        context(&state, &sink, "req-default"),
        FrontendRequest::ExecutionTranscript {
            execution_id: execution.id.clone(),
            run_id: None,
        },
    )
    .await;
    let default_reply = sink.next().await.unwrap();
    match default_reply.payload {
        FrontendEvent::ExecutionTranscriptResult { run_id, segments, .. } => {
            assert_eq!(run_id, None);
            assert!(segments.iter().any(|s| s.markdown.contains("Second attempt output")));
        }
        other => panic!("expected ExecutionTranscriptResult for default resolution, got {other:?}"),
    }
}
