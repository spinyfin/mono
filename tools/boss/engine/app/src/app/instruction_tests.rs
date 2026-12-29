use super::*;
use boss_work_db::WorkDbTestCreators;
use boss_work_db::design_instructions::{InstructionRef, InstructionRefusal};

fn fixture(app_pid: Option<i32>) -> (Arc<ServerState>, tempfile::TempDir, String) {
    let temp = tempfile::tempdir().unwrap();
    let cfg = Arc::new(RuntimeConfig::from_parts(
        boss_engine_runtime::config::WorkConfig::builder()
            .cwd(temp.path().to_path_buf())
            .db_path(temp.path().join("state.db"))
            .build(),
        None,
    ));
    let state =
        ServerState::new_arc_with_app_pid_and_merge_probe(cfg, app_pid, None, ServerStateOverrides::default()).unwrap();
    let db = &state.work_db;
    let product = db
        .create_product(boss_protocol::CreateProductInput::builder().name("Product").build())
        .unwrap();
    let project = db
        .create_project(
            boss_protocol::CreateProjectInput::builder()
                .product_id(&product.id)
                .name("Project")
                .build(),
        )
        .unwrap();
    db.set_project_design_doc(boss_protocol::SetProjectDesignDocInput {
        project_id: project.id.clone(),
        design_doc_repo_remote_url: Some("git@github.com:acme/widget.git".into()),
        design_doc_branch: Some("main".into()),
        design_doc_path: Some("design.md".into()),
        unset: false,
    })
    .unwrap();
    let design = db
        .list_tasks(&product.id, Some(&project.id), None, false)
        .unwrap()
        .into_iter()
        .find(|t| t.kind == boss_protocol::TaskKind::Design)
        .unwrap();
    (state, temp, design.id)
}

fn context(state: &Arc<ServerState>, sink: &Arc<SessionSink>, peer: i32) -> Dispatch {
    Dispatch::builder()
        .server_state(state.clone())
        .work_db(state.work_db.clone())
        .sink(sink.clone())
        .session_id("instruction-test")
        .request_id("instruction-request")
        .peer_pid(peer)
        .recv_instant(std::time::Instant::now())
        .decode_ms(0.0)
        .build()
}

async fn create_instruction(
    state: &Arc<ServerState>,
    design: &str,
    peer: i32,
) -> Result<boss_work_db::design_instructions::ResolvedInstruction, InstructionRefusal> {
    let sink = tests::make_session_sink();
    comments::handle_comments_create(
        context(state, &sink, peer),
        FrontendRequest::CommentsCreate {
            input: boss_protocol::CreateCommentInput {
                artifact_kind: "work_item".into(),
                artifact_id: design.into(),
                doc_version: "v1".into(),
                anchor: boss_protocol::CommentAnchor {
                    exact: "handoff".into(),
                    prefix: String::new(),
                    suffix: String::new(),
                },
                body: "Keep the handoff internal".into(),
                author: "user:owner".into(),
                plain_text_projection_version: 1,
            },
            guide_version_id: None,
        },
    )
    .await;
    let event = sink.next().await.unwrap();
    let FrontendEvent::CommentResult { comment } = event.payload else {
        panic!("unexpected response: {:?}", event.payload)
    };
    state
        .work_db
        .resolve_design_instruction(design, &InstructionRef::DesignComment { comment_id: comment.id })
        .await
        .unwrap()
}

#[tokio::test]
async fn instruction_handlers_ignore_claimed_user_names_and_use_verified_peers() {
    let peer = std::process::id() as i32;
    let (state, _temp, design) = fixture(Some(peer));
    let sink = tests::make_session_sink();
    sessions::handle_register_app_session(context(&state, &sink, peer), FrontendRequest::RegisterAppSession).await;
    assert!(matches!(
        sink.next().await.unwrap().payload,
        FrontendEvent::AppSessionRegistered
    ));
    assert!(create_instruction(&state, &design, peer).await.is_ok());
    state.worker_registry.register(peer, "instruction-worker");
    assert_eq!(
        create_instruction(&state, &design, peer).await,
        Err(InstructionRefusal::NotWrittenByUser)
    );
    let (unknown, _temp, design) = fixture(None);
    assert_eq!(
        create_instruction(&unknown, &design, peer).await,
        Err(InstructionRefusal::AuthorNotVerifiable)
    );
    unknown.set_boss_pid(peer);
    assert_eq!(
        create_instruction(&unknown, &design, peer).await,
        Err(InstructionRefusal::NotWrittenByUser)
    );
}

#[tokio::test]
async fn instruction_handlers_do_not_promote_permissive_app_registration() {
    let peer = std::process::id() as i32;
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead_app = child.id() as i32;
    assert!(child.wait().unwrap().success());
    for original in [None, Some(dead_app)] {
        let (state, _temp, design) = fixture(original);
        let sink = tests::make_session_sink();
        sessions::handle_register_app_session(context(&state, &sink, peer), FrontendRequest::RegisterAppSession).await;
        assert!(matches!(
            sink.next().await.unwrap().payload,
            FrontendEvent::AppSessionRegistered
        ));
        assert_eq!(state.current_app_pid(), Some(peer));
        assert_eq!(
            create_instruction(&state, &design, peer).await,
            Err(InstructionRefusal::AuthorNotVerifiable)
        );
    }
}
