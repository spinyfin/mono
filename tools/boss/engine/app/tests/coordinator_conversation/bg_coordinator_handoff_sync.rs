//! Integration tests for bidirectional knowledge sync between the interactive
//! coordinator and the unattended background coordinator:
//! - Interactive -> Background: read-only `coordinator.handoff` + shared
//!   `coordinator_guidance` cache in start brief, `write_id`-tracked mid-session
//!   deltas across turns and restart adoption, and read-only `boss handoff show`
//!   without `--redeliver`.
//! - Single-writer enforcement: neither workers, progression agents, nor
//!   `PeerClass::BackgroundCoordinator` can write `coordinator.handoff`.
//! - Background -> Interactive: per-generation credential + 8 KiB cap for
//!   `bg_coordinator.notes`, audited `gatekeeper_actions`, and item/global
//!   digest + interactive start-brief rendering without touching chat or
//!   `coordinator.handoff`.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use boss_engine_coordinator_chat_mock_host::MockHost;
use boss_engine_design_docs::{DesignDocsService, GitHubTreeSource};
use boss_engine_runtime::bg_coordinator::{
    BgCoordinatorObserver,
    dispatcher::{BgCoordinatorDispatcher, prompt_event_id},
    environment, lifecycle,
};
use boss_engine_runtime::coordinator_guidance::load_product_guidance;
use boss_engine_runtime::coordinator_handoff::{START_BRIEF_GATEKEEPER_LIMIT, render_background_activity_section};
use boss_engine_runtime::coordinator_tmux::chat_backend::{ChatLaunchContext, ChatPreflightProbe, ChatPreflightResult};
use boss_github::trees::{BlobFetch, RepoTree, TreeApiError, TreeApiErrorKind};
use boss_protocol::{GatekeeperDisposition, GatekeeperTriggerKind, Product};
use boss_work_db::MAX_GATEKEEPER_NOTES_BYTES;
use boss_work_db::gatekeeper_guard::GatekeeperBinding;
use serde_json::{Value, json};

use super::background_confinement::{child_requests, snapshot};
use super::*;
use crate::app::coordinator_handoff;

fn placeholder_outcome(decision: &str) -> Value {
    json!({
        "situation": "A worker requested help.",
        "decision": decision,
        "reason": "The recorded evidence supports this resolution.",
        "actions": ["Applied the resolution."]
    })
}

struct ScriptedGuidanceSource {
    sha: Mutex<Result<String, TreeApiError>>,
    blob: Mutex<Result<String, TreeApiError>>,
}

impl ScriptedGuidanceSource {
    fn serving(sha: &str, body: &str) -> Arc<Self> {
        Arc::new(Self {
            sha: Mutex::new(Ok(sha.to_owned())),
            blob: Mutex::new(Ok(body.to_owned())),
        })
    }

    fn go_offline(&self) {
        *self.sha.lock().unwrap() = Err(TreeApiError {
            kind: TreeApiErrorKind::Unreachable,
            message: "simulated offline github".to_owned(),
        });
    }
}

#[async_trait]
impl GitHubTreeSource for ScriptedGuidanceSource {
    async fn default_branch(&self, _owner: &str, _repo: &str) -> Result<String, TreeApiError> {
        Ok("main".to_owned())
    }
    async fn head_sha(&self, _owner: &str, _repo: &str, _git_ref: &str) -> Result<String, TreeApiError> {
        self.sha.lock().unwrap().clone()
    }
    async fn markdown_tree(&self, _owner: &str, _repo: &str, _sha: &str) -> Result<RepoTree, TreeApiError> {
        unreachable!()
    }
    async fn fetch_blob(
        &self,
        _owner: &str,
        _repo: &str,
        _path: &str,
        _git_ref: &str,
        _etag: Option<&str>,
    ) -> Result<BlobFetch, TreeApiError> {
        self.blob.lock().unwrap().clone().map(|text| BlobFetch::Content {
            text,
            etag: None,
            rate_limit_remaining: None,
        })
    }
}

struct FakePreflight;

#[async_trait]
impl ChatPreflightProbe for FakePreflight {
    async fn check(&self, _: Option<&[String]>) -> anyhow::Result<ChatPreflightResult> {
        Ok(ChatPreflightResult {
            agent_host_bin: "/fake/boss-agent-host".into(),
            adapter_program: "/fake/claude-agent-acp".into(),
            adapter_args: vec![],
            claude_bin: "/fake/claude".into(),
            claude_version: None,
        })
    }
}

struct FakeTmux {
    db: Arc<WorkDb>,
    paths: environment::Paths,
    host: Mutex<Option<MockHost>>,
    token: Mutex<Option<String>>,
    launches: AtomicUsize,
}

#[async_trait]
impl boss_tmux::CommandRunner for FakeTmux {
    async fn run(
        &self,
        _: &Path,
        args: &[std::ffi::OsString],
        _: Option<&Path>,
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        let args: Vec<_> = args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        let stdout = match args.get(2).map(String::as_str) {
            Some("show-environment") => match self.token.lock().unwrap().as_ref() {
                Some(t) => format!("BOSS_SPAWN_TOKEN={t}\n"),
                None => {
                    return Ok(boss_tmux::CommandOutput {
                        success: false,
                        code: Some(1),
                        stdout: String::new(),
                        stderr: format!("can't find session: {}", lifecycle::SESSION),
                    });
                }
            },
            Some("display-message") => match args.last().map(String::as_str) {
                Some("#{pane_pid}") => std::process::id().to_string(),
                Some("#{pane_id}") => "%1".into(),
                _ => "0".into(),
            },
            Some("new-session") => {
                let record = self.db.bg_coordinator_record().unwrap().unwrap();
                let generation = boss_engine_coordinator_chat::GenerationStore::new(self.paths.generations.clone())
                    .open(&record.generation_id)
                    .unwrap();
                let mock = MockHost::start(
                    self.paths.host_socket.parent().unwrap(),
                    generation.wire_path(),
                    vec![],
                    false,
                );
                *self.token.lock().unwrap() = Some(record.spawn_token);
                *self.host.lock().unwrap() = Some(mock);
                self.launches.fetch_add(1, Ordering::SeqCst);
                String::new()
            }
            Some("if-shell") => {
                self.host.lock().unwrap().take();
                self.token.lock().unwrap().take();
                let _ = std::fs::remove_file(&self.paths.host_socket);
                String::new()
            }
            _ => String::new(),
        };
        Ok(boss_tmux::CommandOutput {
            success: true,
            code: Some(0),
            stdout,
            stderr: String::new(),
        })
    }

    async fn run_with_stdin(
        &self,
        program: &Path,
        args: &[std::ffi::OsString],
        cwd: Option<&Path>,
        _: &[u8],
    ) -> std::io::Result<boss_tmux::CommandOutput> {
        self.run(program, args, cwd).await
    }
}

struct ServerObserver(TestServer);

impl BgCoordinatorObserver for ServerObserver {
    fn trust_root(&self, pid: Option<libc::pid_t>) {
        self.0.set_bg_coordinator_pid(pid);
    }
    fn bind(&self, binding: Option<GatekeeperBinding>) {
        self.0.bind_gatekeeper_event(binding);
    }
    fn unbind(&self, event_id: &str) {
        self.0.unbind_gatekeeper_event(event_id);
    }
    fn health(&self, _failure: Option<String>) {}
}

fn dispatch_ctx(state: &TestServer, sink: &Arc<SessionSink>, peer_pid: Option<libc::pid_t>) -> Dispatch {
    state.dispatch_ctx_with_peer_pid(sink, "handoff-sync-test", "req-sync", peer_pid)
}

async fn sole_response(sink: &SessionSink) -> FrontendEvent {
    sink.close();
    let response = sink.next().await.expect("handler must reply").payload;
    assert!(sink.next().await.is_none(), "expected one response");
    response
}

async fn write_interactive_handoff(state: &TestServer, body: &str) -> String {
    let auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();
    let sink = make_session_sink();
    coordinator_handoff::handle_set_coordinator_handoff(
        dispatch_ctx(state, &sink, Some(std::process::id() as libc::pid_t)),
        FrontendRequest::SetCoordinatorHandoff {
            body: body.to_owned(),
            authorization: auth,
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    match sole_response(&sink).await {
        FrontendEvent::CoordinatorHandoffSet { .. } => {}
        other => panic!("expected CoordinatorHandoffSet, got {other:?}"),
    }
    match state.work_db.coordinator_handoff_state() {
        boss_engine_storage_values::HandoffState::Present(handoff) => handoff.write_id,
        other => panic!("expected Present handoff after write, got {other:?}"),
    }
}

async fn wait_prompt_count(tmux: &FakeTmux, count: usize) -> (i64, String) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let prompts = tmux
                .host
                .lock()
                .unwrap()
                .as_ref()
                .map(MockHost::sent_prompts)
                .unwrap_or_default();
            if prompts.len() >= count {
                return prompts[count - 1].clone();
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

async fn wait_idle(session: &lifecycle::Session) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !session.service.is_idle().await.unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

fn enqueue_event(state: &TestServer, product_id: &str, name: &str, payload: &str) -> (String, String) {
    let item = create_test_chore_manual(&state.work_db, product_id.to_owned(), name);
    let exec = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&item.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Running)
                .build(),
        )
        .unwrap();
    state
        .work_db
        .enqueue_gatekeeper_live_signal(&exec.id, GatekeeperTriggerKind::LiveBlocked, payload)
        .unwrap();
    let event_id = state.work_db.list_gatekeeper_events_for_item(&item.id).unwrap()[0]
        .id
        .clone();
    (item.id, event_id)
}

#[tokio::test]
async fn interactive_handoff_and_shared_guidance_flow_to_bg_coordinator_with_write_id_deltas_and_adoption() {
    let guidance_source = ScriptedGuidanceSource::serving(
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "# Shared Product Rules\n- Never auto-enable feature flags.\n",
    );
    let design_docs = Arc::new(DesignDocsService::with_source(guidance_source.clone()));
    // Independent crates cannot FRU `ServerStateOverrides` over crate-private
    // skip fields (`org_recheck`, `trunk_token_store`).
    let mut overrides = ServerStateOverrides::default();
    overrides.design_docs = Some(design_docs.clone());
    let (state, dir) = test_server_state_with_overrides(overrides);
    state.feature_flags.set("background_coordinator", true).unwrap();
    state.set_boss_pid(std::process::id() as libc::pid_t);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "interactive-spawn", "opus", None)
        .unwrap();

    // Register a GitHub-backed product and warm the shared coordinator_guidance
    // cache via the interactive guidance loader, then take GitHub offline to
    // prove boss-bg-coordinator shares the cache.
    let product: Product = state
        .work_db
        .create_product(
            boss_protocol::CreateProductInput::builder()
                .name("Boss")
                .repo_remote_url("git@github.com:spinyfin/mono.git")
                .build(),
        )
        .unwrap();
    let warmed = load_product_guidance(
        &design_docs,
        &state.work_db,
        std::slice::from_ref(&product),
        Duration::from_secs(5),
        1_756_800_000,
    )
    .await;
    assert_eq!(warmed.len(), 1);
    guidance_source.go_offline();

    // Interactive coordinator writes the initial handoff.
    let write_id_1 = write_interactive_handoff(&state, "- greyarea host is offline; do not file chores").await;

    let paths = environment::Paths::under(dir.path());
    let fake_tmux = Arc::new(FakeTmux {
        db: state.work_db.clone(),
        paths: paths.clone(),
        host: Mutex::new(None),
        token: Mutex::new(None),
        launches: AtomicUsize::new(0),
    });
    let observer: Arc<dyn BgCoordinatorObserver> = Arc::new(ServerObserver(state.clone()));
    let host = lifecycle::Host::builder()
        .db(state.work_db.clone())
        .tmux(
            boss_tmux::Tmux::with_runner_and_socket("/fake/tmux", fake_tmux.clone(), boss_tmux::TEST_SOCKET_PATH)
                .unwrap(),
        )
        .paths(paths.clone())
        .engine_socket(dir.path().join("engine.sock"))
        .observer(observer.clone())
        .feature_flags(state.feature_flags.clone())
        .chat(
            ChatLaunchContext::builder()
                .preflight_override(Arc::new(FakePreflight))
                .build(),
        )
        .build();
    let make_dispatcher = || {
        BgCoordinatorDispatcher::builder()
            .db(state.work_db.clone())
            .observer(observer.clone())
            .generations(paths.generations.clone())
            .sweep(Arc::new(
                boss_engine_runtime::gatekeeper_timeout_sweep::GatekeeperTimeoutSweep::builder()
                    .work_db(state.work_db.clone())
                    .feature_flags(state.feature_flags.clone())
                    .build(),
            ))
            .design_docs(design_docs.clone())
            .build()
    };

    let session = host.launch().await.unwrap();
    let gen1_token = session.record.spawn_token.clone();
    let dispatcher = make_dispatcher();

    // Turn 1: injects read-only coordinator.handoff, cached BOSS_COORDINATOR.md,
    // and per-generation notes credential strictly before the worker fence.
    let (_item1, event1) = enqueue_event(&state, &product.id, "First blocker", "worker asks about greyarea");
    dispatcher.drain(&session).await.unwrap();
    let (req1, prompt1) = wait_prompt_count(&fake_tmux, 1).await;
    assert_eq!(prompt_event_id(&prompt1), Some(event1.as_str()));
    let (before_fence, _) = prompt1.split_once("<untrusted-worker-evidence").unwrap();
    assert!(before_fence.contains("greyarea host is offline"), "{before_fence}");
    assert!(before_fence.contains("CACHED (NOT freshly loaded)"), "{before_fence}");
    assert!(
        before_fence.contains("Never auto-enable feature flags"),
        "{before_fence}"
    );
    assert!(before_fence.contains(&gen1_token), "{before_fence}");
    assert_eq!(
        dispatcher.last_delivered_handoff_write_id().as_deref(),
        Some(write_id_1.as_str())
    );

    state
        .work_db
        .mark_gatekeeper_event_resolved(&event1, GatekeeperDisposition::Answered, Some("Handled"), None)
        .unwrap();
    fake_tmux.host.lock().unwrap().as_ref().unwrap().finish_prompt(req1);
    wait_idle(&session).await;

    // Turn 2 (unchanged handoff): no start brief and no delta update.
    let (_item2, event2) = enqueue_event(&state, &product.id, "Second blocker", "another question");
    dispatcher.drain(&session).await.unwrap();
    let (req2, prompt2) = wait_prompt_count(&fake_tmux, 2).await;
    assert_eq!(prompt_event_id(&prompt2), Some(event2.as_str()));
    assert!(
        !prompt2.contains("Boss background coordinator session start"),
        "{prompt2}"
    );
    assert!(
        !prompt2.contains("Updated interactive coordinator handoff"),
        "{prompt2}"
    );
    state
        .work_db
        .mark_gatekeeper_event_resolved(&event2, GatekeeperDisposition::Answered, Some("Handled"), None)
        .unwrap();
    fake_tmux.host.lock().unwrap().as_ref().unwrap().finish_prompt(req2);
    wait_idle(&session).await;

    // Simulated engine restart & adoption: fresh dispatcher recovers durable
    // sync state, skips start brief, and delivers a delta after SetCoordinatorHandoff.
    session.service.shutdown().await;
    let adopted = host.adopt().await.unwrap().unwrap();
    let adopted_dispatcher = make_dispatcher();

    // Write new handoff as interactive coordinator (temporarily clear bg pid so
    // the test process classifies as interactive coordinator).
    state.set_bg_coordinator_pid(None);
    let write_id_2 = write_interactive_handoff(&state, "- greyarea is back online; resume normal triage").await;
    assert_ne!(write_id_2, write_id_1);
    state.set_bg_coordinator_pid(Some(std::process::id() as libc::pid_t));

    let (_item3, event3) = enqueue_event(&state, &product.id, "Third blocker", "post-update question");
    adopted_dispatcher.drain(&adopted).await.unwrap();
    let (req3, prompt3) = wait_prompt_count(&fake_tmux, 3).await;
    assert_eq!(prompt_event_id(&prompt3), Some(event3.as_str()));
    assert!(
        !prompt3.contains("Boss background coordinator session start"),
        "{prompt3}"
    );
    assert!(prompt3.contains("Updated interactive coordinator handoff"), "{prompt3}");
    assert!(prompt3.contains("greyarea is back online"), "{prompt3}");
    assert_eq!(
        adopted_dispatcher.last_delivered_handoff_write_id().as_deref(),
        Some(write_id_2.as_str())
    );
    state
        .work_db
        .mark_gatekeeper_event_resolved(&event3, GatekeeperDisposition::Answered, Some("Handled"), None)
        .unwrap();
    fake_tmux.host.lock().unwrap().as_ref().unwrap().finish_prompt(req3);
    wait_idle(&adopted).await;

    // Generation rotation: fresh generation gets a new start brief + new notes credential.
    host.retire(Some(adopted)).await.unwrap();
    let gen2 = host.launch().await.unwrap();
    assert_ne!(gen2.record.spawn_token, gen1_token);
    let (_item4, event4) = enqueue_event(&state, &product.id, "Fourth blocker", "rotated generation");
    adopted_dispatcher.drain(&gen2).await.unwrap();
    let (req4, prompt4) = wait_prompt_count(&fake_tmux, 1).await;
    assert_eq!(prompt_event_id(&prompt4), Some(event4.as_str()));
    assert!(
        prompt4.contains("Boss background coordinator session start"),
        "{prompt4}"
    );
    assert!(prompt4.contains("greyarea is back online"), "{prompt4}");
    assert!(prompt4.contains(&gen2.record.spawn_token), "{prompt4}");
    assert!(!prompt4.contains(&gen1_token), "{prompt4}");
    fake_tmux.host.lock().unwrap().as_ref().unwrap().finish_prompt(req4);
    host.retire(Some(gen2)).await.unwrap();
}

#[tokio::test]
async fn background_coordinator_has_readonly_handoff_access_and_neither_bg_nor_workers_can_write() {
    let (state, _dir) = test_server_state();
    state
        .feature_flags
        .set(boss_feature_flags::COORDINATOR_STRUCTURED_HANDOFF_FLAG, false)
        .unwrap();
    let my_pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(my_pid);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "interactive-token", "opus", None)
        .unwrap();
    write_interactive_handoff(&state, "- operator-stated prohibition: keep greyarea muted").await;
    let real_interactive_auth = state.work_db.coordinator_handoff_authorization().unwrap().unwrap();

    // Background coordinator (even sharing ancestor PID with boss_pid):
    // 1. Read-only `GetCoordinatorHandoff { redeliver: false }` succeeds.
    state.set_bg_coordinator_pid(Some(my_pid));
    assert_eq!(state.classify_peer(Some(my_pid)), PeerClass::BackgroundCoordinator);
    let read_replies = child_requests(
        state.clone(),
        &[json!({"type": "get_coordinator_handoff", "redeliver": false})],
    )
    .await;
    assert_eq!(read_replies[0]["payload"]["type"], "coordinator_handoff_result");
    assert_eq!(
        read_replies[0]["payload"]["handoff"]["body"],
        "- operator-stated prohibition: keep greyarea muted"
    );
    assert!(read_replies[0]["payload"].get("authorization_delivery").is_none());

    // 2. `--redeliver`, `SetCoordinatorHandoff` (even with the real interactive
    //    credential), and `VerifyCoordinatorResetRequest` are all refused, both
    //    at socket confinement and at handler defense-in-depth.
    let before = snapshot(&state);
    let denied_replies = child_requests(
        state.clone(),
        &[
            json!({"type": "get_coordinator_handoff", "redeliver": true}),
            json!({"type": "set_coordinator_handoff", "body": "bg hijack", "authorization": real_interactive_auth}),
            json!({"type": "verify_coordinator_reset_request", "request_id": "any", "authorization": true}),
        ],
    )
    .await;
    for reply in denied_replies {
        assert_eq!(reply["payload"]["type"], "worker_tier_denied", "{reply}");
    }
    assert_eq!(snapshot(&state), before);

    // Direct handler calls also refuse background writes, redeliver, and verify.
    let sink = make_session_sink();
    coordinator_handoff::handle_set_coordinator_handoff(
        dispatch_ctx(&state, &sink, Some(my_pid)),
        FrontendRequest::SetCoordinatorHandoff {
            body: "direct bg hijack".into(),
            authorization: real_interactive_auth.clone(),
            expected_write_id: None,
            mutation: None,
        },
    )
    .await;
    let FrontendEvent::WorkError { message } = sole_response(&sink).await else {
        panic!("expected WorkError on direct bg SetCoordinatorHandoff");
    };
    assert!(message.contains("read-only"), "{message}");

    let sink = make_session_sink();
    coordinator_handoff::handle_get_coordinator_handoff(
        dispatch_ctx(&state, &sink, Some(my_pid)),
        FrontendRequest::GetCoordinatorHandoff { redeliver: true },
    )
    .await;
    let FrontendEvent::WorkError { message } = sole_response(&sink).await else {
        panic!("expected WorkError on direct bg GetCoordinatorHandoff(redeliver=true)");
    };
    assert!(message.contains("redelivery is unavailable"), "{message}");

    let sink = make_session_sink();
    coordinator_handoff::handle_verify_coordinator_reset_request(
        dispatch_ctx(&state, &sink, Some(my_pid)),
        FrontendRequest::VerifyCoordinatorResetRequest {
            request_id: "any".into(),
            authorization: true,
        },
    )
    .await;
    assert!(matches!(sole_response(&sink).await, FrontendEvent::WorkError { .. }));

    // 3. Workers and progression agents (even with worker_rpc_tier=false and
    //    the real interactive credential) cannot read OR write coordinator.handoff.
    state.set_bg_coordinator_pid(None);
    state.feature_flags.set("worker_rpc_tier", false).unwrap();
    state.worker_registry.register(my_pid, "worker-exec");
    let worker_replies = child_requests(
        state.clone(),
        &[
            json!({"type": "get_coordinator_handoff", "redeliver": false}),
            json!({"type": "set_coordinator_handoff", "body": "worker hijack", "authorization": real_interactive_auth}),
        ],
    )
    .await;
    for reply in worker_replies {
        assert_eq!(reply["payload"]["type"], "work_error", "{reply}");
    }
    state.worker_registry.unregister(my_pid);
    assert_eq!(snapshot(&state), before);
}

#[tokio::test]
async fn background_notes_and_actions_surface_in_interactive_reads_without_touching_handoff_or_chat() {
    let (state, _dir) = test_server_state();
    let my_pid = std::process::id() as libc::pid_t;
    state.set_boss_pid(my_pid);
    state
        .work_db
        .record_coordinator_tmux_spawn_intent("boss-coordinator", "interactive-token", "opus", None)
        .unwrap();
    write_interactive_handoff(&state, "- operator fact: keep staging frozen").await;
    let handoff_before = state.work_db.coordinator_handoff_state();

    let product = create_test_product(&state.work_db);
    let asking = create_test_chore_manual(&state.work_db, product.id.clone(), "Blocked task");
    let unrelated = create_test_chore_manual(&state.work_db, product.id.clone(), "Unrelated task");
    let execution = state
        .work_db
        .create_execution(
            boss_protocol::CreateExecutionInput::builder()
                .work_item_id(&asking.id)
                .kind(boss_protocol::ExecutionKind::ChoreImplementation)
                .status(boss_protocol::ExecutionStatus::Completed)
                .build(),
        )
        .unwrap();
    {
        let conn = state.work_db.connect().unwrap();
        conn.execute(
            "UPDATE tasks SET status = 'blocked', blocked_reason = 'awaiting_gatekeeper' WHERE id = ?1",
            [&asking.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO gatekeeper_events (id, work_item_id, product_id, execution_id, trigger_kind, original_payload_json, task_snapshot_updated_at, task_description_sha256, state, coordinator_spawn_token, created_at, started_at)
             VALUES ('gk_sync', ?1, ?2, ?3, 'declared_blocked', '{}', ?4, ?5, 'evaluating', 'bg-gen-secret', '1756800000', '1756800000')",
            rusqlite::params![
                asking.id,
                product.id,
                execution.id,
                asking.updated_at,
                boss_work_db::gatekeeper::task_description_sha256(&asking.description),
            ],
        )
        .unwrap();
    }
    state.set_bg_coordinator_pid(Some(my_pid));
    state.bind_gatekeeper_event(Some(GatekeeperBinding {
        event_id: "gk_sync".into(),
        spawn_token: "bg-gen-secret".into(),
    }));

    // Enforce per-generation credential and exact 8 KiB cap on WriteGatekeeperNotes.
    let bad = child_requests(
        state.clone(),
        &[
            json!({"type": "write_gatekeeper_notes", "event_id": "gk_sync", "spawn_token": "", "body": "no cred"}),
            json!({"type": "write_gatekeeper_notes", "event_id": "gk_sync", "spawn_token": "wrong", "body": "bad cred"}),
            json!({"type": "write_gatekeeper_notes", "event_id": "gk_sync", "spawn_token": "bg-gen-secret", "body": "x".repeat(MAX_GATEKEEPER_NOTES_BYTES + 1)}),
        ],
    )
    .await;
    for reply in bad {
        assert_eq!(reply["payload"]["reason"], "scope", "{reply}");
    }

    // Exact 8 KiB event note succeeds; subsequent notes retain their own audit rows.
    let exact_cap = child_requests(
        state.clone(),
        &[json!({"type": "write_gatekeeper_notes", "event_id": "gk_sync", "spawn_token": "bg-gen-secret", "body": "x".repeat(MAX_GATEKEEPER_NOTES_BYTES)})],
    )
    .await;
    assert_eq!(exact_cap[0]["payload"]["type"], "gatekeeper_notes_written");

    let bg_actions = child_requests(
        state.clone(),
        &[
            json!({"type": "write_gatekeeper_notes", "event_id": "gk_sync", "spawn_token": "bg-gen-secret", "body": "- Two workers hit missing Bazel rule in shared_lib"}),
            json!({"type": "create_chore", "product_id": product.id, "name": "Fix shared_lib rule", "autostart": false}),
        ],
    )
    .await;
    assert_eq!(bg_actions[0]["payload"]["type"], "gatekeeper_notes_written");
    assert_eq!(bg_actions[1]["payload"]["type"], "work_item_created");
    let prereq_id = bg_actions[1]["payload"]["item"]["id"].as_str().unwrap().to_owned();

    let session_write = child_requests(
        state.clone(),
        &[json!({"type": "write_gatekeeper_notes", "event_id": "gk_sync", "spawn_token": "bg-gen-secret", "body": "Cross-cutting session observation", "session": true})],
    ).await;
    assert_eq!(session_write[0]["payload"]["type"], "gatekeeper_notes_written");

    let link_and_resolve = child_requests(
        state.clone(),
        &[
            json!({"type": "add_dependency", "dependent": asking.id, "prerequisite": prereq_id}),
            json!({
                "type": "resolve_gatekeeper_event",
                "event_id": "gk_sync",
                "outcome": placeholder_outcome("Linked asking item to shared Bazel rule prerequisite"),
                "resolution": {"outcome": "answer"}
            }),
        ],
    )
    .await;
    assert_eq!(link_and_resolve[0]["payload"]["type"], "dependency_added");
    assert_eq!(link_and_resolve[1]["payload"]["type"], "gatekeeper_event");

    // Background activity must never alter coordinator.handoff or attach interactive chat.
    assert_eq!(state.work_db.coordinator_handoff_state(), handoff_before);
    assert!(state.live_coordinator_chat_service().is_none());

    // Switch back to interactive coordinator peer and inspect reads used by
    // `boss handoff show`, `boss task show`, and interactive session-start brief.
    state.set_bg_coordinator_pid(None);
    let interactive_reads = child_requests(
        state.clone(),
        &[
            json!({"type": "get_gatekeeper_digest", "product_id": null, "limit": 10}),
            json!({"type": "get_gatekeeper_digest", "product_id": null, "work_item_id": asking.id, "limit": 10}),
            json!({"type": "get_gatekeeper_digest", "product_id": null, "work_item_id": prereq_id, "limit": 10}),
            json!({"type": "get_gatekeeper_digest", "product_id": null, "work_item_id": unrelated.id, "limit": 10}),
        ],
    )
    .await;
    for (index, reply) in interactive_reads.iter().enumerate() {
        assert_eq!(reply["payload"]["type"], "gatekeeper_digest", "{reply}");
        assert!(
            !reply.to_string().contains("bg-gen-secret"),
            "notes credential must never leak in reads: {reply}"
        );
        let notes = reply["payload"]["digest"]["notes"].as_str().unwrap();
        let scratchpad = notes.split("\n\n## Engine-recorded event outcomes\n").next().unwrap();
        assert_eq!(
            scratchpad,
            if index == 0 {
                "Cross-cutting session observation"
            } else {
                ""
            }
        );
        if index < 3 {
            assert!(
                notes.ends_with(&format!("- gk_sync ({}): answered\n", asking.id)),
                "{notes}"
            );
        } else {
            assert!(notes.is_empty());
        }
    }
    let item_note = "Two workers hit missing Bazel rule in shared_lib";
    assert!(interactive_reads[0].to_string().contains(item_note));
    assert!(interactive_reads[1].to_string().contains(item_note));
    for reply in &interactive_reads[1..] {
        assert!(!reply.to_string().contains("Cross-cutting session observation"));
    }
    // Even a related item that shares this event must not inherit its note.
    for reply in &interactive_reads[2..] {
        assert!(!reply.to_string().contains(item_note));
    }
    // Global, asking item, and created prerequisite all see gk_sync; unrelated item does not.
    assert_eq!(
        interactive_reads[0]["payload"]["digest"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        interactive_reads[1]["payload"]["digest"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        interactive_reads[2]["payload"]["digest"]["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        interactive_reads[3]["payload"]["digest"]["events"]
            .as_array()
            .unwrap()
            .len(),
        0
    );

    // Interactive session-start brief renders background-authored notes + actions.
    let digest = state
        .work_db
        .gatekeeper_digest(None, START_BRIEF_GATEKEEPER_LIMIT)
        .unwrap();
    let rendered = render_background_activity_section(Some(&digest), None, 1_756_800_120);
    assert!(
        rendered.contains("Background coordinator activity (background-authored"),
        "{rendered}"
    );
    assert!(rendered.contains("NOT by the operator"), "{rendered}");
    assert!(
        rendered.contains("Two workers hit missing Bazel rule in shared_lib"),
        "{rendered}"
    );
    assert!(rendered.contains("`gk_sync`"), "{rendered}");
    assert!(
        rendered.contains("`create_followup`") || rendered.contains("`create_prerequisite`"),
        "{rendered}"
    );
    assert!(rendered.contains("`add_dependency`"), "{rendered}");
    assert!(!rendered.contains("bg-gen-secret"), "{rendered}");
}
