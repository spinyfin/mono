use super::*;
use boss_engine_acp_worker::{
    AcpControllerTuning, AcpStopReason, AcpTakeoverConfig, AcpWorkerController, AcpWorkerError,
};
use boss_engine_driver::opencode::OpencodeBedrockDriver;
use boss_engine_driver::{AgentDriver, EnvDirective, HARNESS_OPENCODE, SpawnRequest, WorkerErrorClass};
use std::time::{Duration, Instant};

mod fixture;
use fixture::*;

#[tokio::test]
async fn spawn_plan_exports_token_from_file_and_points_at_guards() -> Result<()> {
    let fixture = provision_for(Scenario::Brief).await?;
    let plan = OpencodeBedrockDriver::default().spawn_invocation(
        SpawnRequest::builder()
            .model(MODEL)
            .non_opus_auto_mode(false)
            .run_id(run_id_for(Scenario::Brief))
            .build(),
    );
    assert!(
        plan.env.iter().any(|directive| matches!(
            directive,
            EnvDirective::ExportFromFile(key, path)
                if key == "AWS_BEARER_TOKEN_BEDROCK" && path.ends_with("bedrock-token")
        )),
        "the pane must cat the per-run token file, not embed the secret"
    );
    assert!(
        plan.env
            .iter()
            .any(|directive| matches!(directive, EnvDirective::Set(key, _) if key == "OPENCODE_BOSS_GUARDS")),
        "PreToolUse guards must be wired for root and task subagents"
    );
    assert!(plan.command.contains("boss-agent-host"), "{}", plan.command);
    assert!(plan.command.contains(" acp"), "{}", plan.command);
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_delivers_brief_reports_usage_and_survives_takeover() -> Result<()> {
    let fixture = provision_for(Scenario::Brief).await?;
    let state = &fixture.state;
    let workspace = &fixture.workspace;
    let mock = &fixture.mock;
    let session = PackagedSession::start(workspace, state).await?;
    let handle = session
        .controller
        .send_brief("Deliver the mock brief.")
        .await
        .map_err(|err| anyhow!("send brief: {err}"))?;
    let outcome = handle
        .wait_completed()
        .await
        .map_err(|err| anyhow!("brief completed: {err}"))?;
    assert!(
        matches!(outcome.stop_reason, AcpStopReason::EndTurn),
        "{:?}",
        outcome.stop_reason
    );
    let path = mock.last_path()?.context("mock recorded a path")?;
    assert!(path.contains("converse-stream"), "ConverseStream path, got {path}");
    assert!(path.contains(MODEL), "request must name {MODEL}, got {path}");
    let body = mock.last_body()?.context("mock recorded a body")?;
    let parsed: serde_json::Value = serde_json::from_slice(&body).context("converse body json")?;
    assert!(
        parsed["messages"]
            .as_array()
            .context("request messages")?
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|block| block["text"]
                        .as_str()
                        .is_some_and(|text| text.contains("Deliver the mock brief."))))),
        "brief text must reach the model messages, got {parsed}"
    );
    wait_for_path(&session.usage_path, Duration::from_secs(15))?;
    let usage = fs::read_to_string(&session.usage_path)?;
    let record: serde_json::Value = serde_json::from_str(usage.lines().next().context("usage.jsonl line")?)?;
    assert_eq!(record["input_tokens"], 11);
    assert_eq!(record["output_tokens"], 7);
    assert_eq!(record["cache_read_tokens"], 13);
    assert_eq!(record["cache_write_tokens"], 17);
    session.controller.disconnect().await;
    let last_seq = session.controller.last_seq();
    let takeover = AcpTakeoverConfig::builder()
        .replay_from(1)
        .journal_path(session.journal.clone())
        .build();
    let adopted = AcpWorkerController::takeover(
        &session.endpoint,
        &takeover,
        AcpControllerTuning::builder()
            .connect_timeout(Duration::from_secs(20))
            .takeover_timeout(Duration::from_secs(20))
            .request_timeout(Duration::from_secs(90))
            .build(),
    )
    .await
    .map_err(|err| anyhow!("takeover: {err}"))?;
    assert!(adopted.last_seq() >= last_seq);
    let follow = adopted
        .send_brief("A second turn after restart.")
        .await
        .map_err(|err| anyhow!("follow-up: {err}"))?;
    follow
        .wait_completed()
        .await
        .map_err(|err| anyhow!("follow-up completed: {err}"))?;
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_cancels_a_held_turn() -> Result<()> {
    let fixture = provision_for(Scenario::Cancel).await?;
    let state = &fixture.state;
    let workspace = &fixture.workspace;
    let mock = &fixture.mock;
    let session = PackagedSession::start(workspace, state).await?;
    let mut handle = session
        .controller
        .send_brief("Hold this turn for cancel.")
        .await
        .map_err(|err| anyhow!("send: {err}"))?;
    handle
        .wait_dispatched()
        .await
        .map_err(|err| anyhow!("dispatched: {err}"))?;
    let held = Instant::now();
    while mock.request_count()? == 0 && held.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    anyhow::ensure!(
        mock.request_count()? >= 1,
        "mock never received the held ConverseStream request"
    );
    let cancel_sent = session
        .controller
        .cancel_active_turn()
        .await
        .map_err(|err| anyhow!("cancel: {err}"))?;
    let outcome = tokio::time::timeout(Duration::from_secs(20), handle.wait_completed())
        .await
        .with_context(|| {
            let journal = fs::read_to_string(&session.journal).unwrap_or_default();
            format!(
                "cancel must complete while the mock still holds the response (cancel_sent={cancel_sent}, status={:?})\njournal:\n{journal}",
                session.controller.status(),
            )
        })?
        .map_err(|err| anyhow!("cancelled turn: {err}"))?;
    assert!(
        !mock.responded()?,
        "the mock must still be holding when the cancelled turn completes"
    );
    assert!(
        matches!(outcome.stop_reason, AcpStopReason::Cancelled),
        "{:?}",
        outcome.stop_reason
    );
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_records_max_tokens_then_continues() -> Result<()> {
    let fixture = provision_for(Scenario::MaxTokens).await?;
    let state = &fixture.state;
    let workspace = &fixture.workspace;
    let session = PackagedSession::start(workspace, state).await?;
    let first = session
        .controller
        .send_brief("Truncate this turn.")
        .await
        .map_err(|err| anyhow!("first: {err}"))?;
    first
        .wait_completed()
        .await
        .map_err(|err| anyhow!("first completed: {err}"))?;
    wait_for_path(&session.usage_path, Duration::from_secs(15))?;
    let usage = fs::read_to_string(&session.usage_path)?;
    let first_record: serde_json::Value = serde_json::from_str(usage.lines().next().context("first usage line")?)?;
    assert_eq!(first_record["finish_reason"], "length");
    let second = session
        .controller
        .send_brief("Continue after max_tokens.")
        .await
        .map_err(|err| anyhow!("second: {err}"))?;
    let outcome = second
        .wait_completed()
        .await
        .map_err(|err| anyhow!("second completed: {err}"))?;
    assert!(
        matches!(outcome.stop_reason, AcpStopReason::EndTurn),
        "{:?}",
        outcome.stop_reason
    );
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_absorbs_a_429_storm_then_delivers() -> Result<()> {
    let fixture = provision_for(Scenario::ThrottleStorm).await?;
    let state = &fixture.state;
    let workspace = &fixture.workspace;
    let mock = &fixture.mock;
    let session = PackagedSession::start(workspace, state).await?;
    let handle = session
        .controller
        .send_brief("Retry through the mock 429 storm.")
        .await
        .map_err(|err| anyhow!("send: {err}"))?;
    let outcome = handle
        .wait_completed()
        .await
        .map_err(|err| anyhow!("storm completed: {err}"))?;
    assert!(
        matches!(outcome.stop_reason, AcpStopReason::EndTurn),
        "{:?}",
        outcome.stop_reason
    );
    assert!(
        mock.request_count()? >= 6,
        "plugin retries should absorb five 429s, got {}",
        mock.request_count()?
    );
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_maps_expired_token_to_an_error() -> Result<()> {
    let fixture = provision_for(Scenario::Expired).await?;
    let state = &fixture.state;
    let workspace = &fixture.workspace;
    let session = PackagedSession::start(workspace, state).await?;
    let handle = session
        .controller
        .send_brief("This credential is expired.")
        .await
        .map_err(|err| anyhow!("send: {err}"))?;
    let error = handle
        .wait_completed()
        .await
        .expect_err("expired credentials must fail the turn");
    assert!(
        matches!(error, AcpWorkerError::Rpc { ref method, .. } if method == "session/prompt"),
        "{error:?}"
    );
    let message = error.to_string();
    assert!(message.contains("ExpiredTokenException"), "{message}");
    assert_eq!(
        OpencodeBedrockDriver::default().classify_error(&message),
        WorkerErrorClass::Permanent
    );
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_enforces_provisioned_guards_and_scrubs_root_and_subagent_tokens() -> Result<()> {
    let fixture = provision_for(Scenario::Guards).await?;
    let session = PackagedSession::start(&fixture.workspace, &fixture.state).await?;
    let handle = session
        .controller
        .send_brief("Exercise root and task subagent guards.")
        .await?;
    let outcome = handle.wait_completed().await?;
    assert_eq!(outcome.stop_reason, AcpStopReason::EndTurn);
    let requests = fixture.mock.snapshot()?;
    let tool_results: Vec<_> = requests["requests"]
        .as_array()
        .context("mock requests")?
        .iter()
        .flat_map(|request| request["messages"].as_array().into_iter().flatten())
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter_map(|block| block.get("toolResult"))
        .collect();
    for marker in ["ROOT_TOKEN_SCRUBBED", "SUB_TOKEN_SCRUBBED"] {
        assert!(
            fixture.workspace.join(marker).is_file(),
            "{marker}: tool shell must run without the bearer token: {tool_results:?}"
        );
    }
    for marker in ["DENIED_ROOT", "DENIED_SUBAGENT"] {
        assert!(
            !fixture.workspace.join(marker).exists(),
            "{marker}: protected token read must be blocked before executing"
        );
    }
    for (marker, prompt) in [
        ("DENIED_ROOT", "Exercise root and task subagent guards."),
        ("DENIED_SUBAGENT", "Exercise the subagent guards, then finish."),
    ] {
        assert!(
            saw_guard_denial(&requests, marker, prompt),
            "missing guard refusal in the expected session for {marker}: {requests}"
        );
    }
    let journal = fs::read_to_string(&session.journal)?;
    for (name, text) in [("ACP journal", journal), ("model requests", requests.to_string())] {
        assert!(!text.contains(TOKEN), "bearer token leaked into {name}");
        assert!(
            !text.contains("LEAKED_INHERITED_TOKEN"),
            "inherited token leaked into {name}"
        );
    }
    fixture.mock.assert_valid()?;
    Ok(())
}

#[tokio::test]
async fn packaged_opencode_streams_joined_messages_replays_encrypted_reasoning_and_projects_thoughts() -> Result<()> {
    use boss_engine::transcript_markdown::TranscriptEventKind;
    use boss_protocol::{CoordinatorChatItemKind, CoordinatorChatMessageRole};

    let default_store = boss_engine_driver::transcript_store::transcript_store_root()?;
    let fixture = provision_for(Scenario::Communication).await?;
    let session = PackagedSession::start(&fixture.workspace, &fixture.state).await?;
    let handle = session
        .controller
        .send_brief("Verify Bedrock worker communication.")
        .await?;
    let outcome = handle.wait_completed().await?;
    assert_eq!(outcome.stop_reason, AcpStopReason::EndTurn);

    let snapshot = fixture.mock.snapshot()?;
    let requests = snapshot["requests"].as_array().context("mock requests")?;
    assert_eq!(requests.len(), 2, "expected tool-use step then summary step");
    assert_eq!(
        requests[0]
            .pointer("/additionalModelRequestFields/reasoningConfig/maxReasoningEffort")
            .and_then(|value| value.as_str()),
        Some("low"),
        "default packaged opencode requests should use low reasoning effort: {}",
        requests[0]
    );
    let replayed_redacted = requests[1]["messages"]
        .as_array()
        .context("turn 2 messages")?
        .iter()
        .any(|msg| {
            msg["role"] == "assistant"
                && msg["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|block| {
                        block
                            .pointer("/reasoningContent/redactedContent")
                            .and_then(|v| v.as_str())
                            == Some("ZW5jcnlwdGVkLXJlYXNvbmluZy1ibG9i")
                    })
                })
        });
    assert!(
        replayed_redacted,
        "opencode must send encrypted reasoningContent.redactedContent back unmodified on the next request: {}",
        requests[1]
    );

    // 1. Worker conversation view (real engine RPC + ConversationReducer):
    //    Step 1 has encrypted reasoning + multi-chunk text + tool call -> [Message, ToolCall] with no empty thought.
    //    Step 2 has readable reasoning + multi-chunk summary -> [Thought, Message].
    let engine = TestEngine::spawn_with(TestEngineOptions {
        on_disk_db: true,
        local_capabilities: Some(hosted_claude_and_bedrock_capabilities()),
        ..Default::default()
    })
    .await?;
    let db = WorkDb::open(engine.db_path.clone())?;
    let mut app_client = BossClient::connect_socket(engine.socket_str()).await?;
    set_flag(&mut app_client, boss_feature_flags::WORKER_CONVERSATION_FEED_FLAG, true).await?;
    let product_id = create_product(&mut app_client).await?;
    let chore = db.fixture_chore(
        CreateChoreInput::builder()
            .product_id(product_id)
            .name("Bedrock communication")
            .autostart(false)
            .build(),
    )?;
    let execution = ready_chore(&db, &chore.id);
    db.record_execution_launch_config(&execution.id, "bedrock", MODEL, None)?;
    db.connect()?.execute(
        "UPDATE work_executions SET driver_runtime_state=?1 WHERE id=?2",
        [
            serde_json::json!({"harness": HARNESS_OPENCODE}).to_string(),
            execution.id.clone(),
        ],
    )?;
    let engine_sessions =
        boss_engine_driver::transcript_store::durable_sessions_dir(&default_store, "bedrock", &execution.id)?;
    fs::create_dir_all(&engine_sessions)?;
    fs::copy(&session.journal, engine_sessions.join("acp-journal.jsonl"))?;

    match app_client.send_request(&FrontendRequest::RegisterAppSession).await? {
        FrontendEvent::AppSessionRegistered => {}
        other => anyhow::bail!("expected AppSessionRegistered, got {other:?}"),
    }
    let view = match app_client
        .send_request(&FrontendRequest::WorkerConversation {
            run_id: execution.id.clone(),
            before_seq: None,
            limit: None,
        })
        .await?
    {
        FrontendEvent::WorkerConversation { view, .. } => *view,
        other => anyhow::bail!("expected WorkerConversation, got {other:?}"),
    };
    assert_eq!(view.unavailable, None, "{view:?}");
    let view_items: Vec<String> = view
        .items
        .iter()
        .filter_map(|item| match &item.kind {
            CoordinatorChatItemKind::Thought(t) => Some(format!("thought:{}", t.text)),
            CoordinatorChatItemKind::Message(m) if m.role == CoordinatorChatMessageRole::Coordinator => {
                Some(format!("msg:{}", m.text))
            }
            CoordinatorChatItemKind::ToolCall(t) => {
                Some(format!("tool:{}", t.tool_name.as_deref().unwrap_or(&t.title)))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        view_items,
        vec![
            "msg:Inspecting workspace before running check.".to_owned(),
            "tool:bash".to_owned(),
            "thought:Workspace check succeeded; writing summary.".to_owned(),
            "msg:` field.\n- Targeted Bazel tests passed; all required Buildkite checks are green.\n- No findings"
                .to_owned(),
        ]
    );

    // 2. Transcript normalizer + markdown renderer (`bossctl agents transcript` / ExecutionTranscript):
    let journal_text = fs::read_to_string(&session.journal)?;
    let driver = OpencodeBedrockDriver::default();
    let transcript_events = boss_engine::driver_transcript::parse_transcript_with_driver(Some(&driver), &journal_text);
    let transcript_summary: Vec<String> = transcript_events
        .iter()
        .filter_map(|event| match &event.kind {
            TranscriptEventKind::AssistantText(text) => Some(format!("msg:{text}")),
            TranscriptEventKind::Thinking(text) => Some(format!("thought:{text}")),
            TranscriptEventKind::ToolUse { name, .. } => Some(format!("tool:{name}")),
            _ => None,
        })
        .collect();
    assert_eq!(
        transcript_summary,
        vec![
            "msg:Inspecting workspace before running check.".to_owned(),
            "tool:Bash".to_owned(),
            "thought:Workspace check succeeded; writing summary.".to_owned(),
            "msg:` field.\n- Targeted Bazel tests passed; all required Buildkite checks are green.\n- No findings"
                .to_owned(),
        ]
    );
    fixture.mock.assert_valid()?;
    Ok(())
}

fn saw_guard_denial(snapshot: &serde_json::Value, marker: &str, prompt: &str) -> bool {
    snapshot["requests"].as_array().is_some_and(|requests| {
        requests.iter().any(|request| {
            let expected_session = request["messages"].as_array().is_some_and(|messages| {
                messages.iter().any(|message| {
                    message["role"] == "user"
                        && message["content"].as_array().is_some_and(|content| {
                            content
                                .iter()
                                .any(|block| block["text"].as_str().is_some_and(|text| text.contains(prompt)))
                        })
                })
            });
            if !expected_session {
                return false;
            }
            request["messages"].as_array().is_some_and(|messages| {
                messages.windows(2).any(|pair| {
                    pair[0]["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            let tool = &block["toolUse"];
                            tool["input"]["command"]
                                .as_str()
                                .is_some_and(|command| command.contains(marker))
                                && pair[1]["content"].as_array().is_some_and(|results| {
                                    results.iter().any(|result| {
                                        result["toolResult"]["toolUseId"] == tool["toolUseId"]
                                            && result["toolResult"]
                                                .to_string()
                                                .contains("Boss PreToolUse guard denied tool execution")
                                    })
                                })
                        })
                    })
                })
            })
        })
    })
}
