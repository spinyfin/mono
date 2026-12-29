//! Fixtures shared with remaining private app cases.
use crate::prelude::*;
use crate::session_fixtures::FixtureSession;

pub async fn answer_list_hosted_panes(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    sink: &dyn FixtureSession,
    hosted: Vec<(String, u8)>,
) {
    let envelope = tokio::time::timeout(Duration::from_secs(10), sink.next())
        .await
        .expect("ListHostedPanes request timed out")
        .expect("ListHostedPanes request");
    let request_id = match &envelope.payload {
        FrontendEvent::EngineRequest {
            request_id,
            request: EngineToAppRequest::ListHostedPanes(_),
        } => request_id.clone(),
        other => panic!("expected ListHostedPanes EngineRequest, got {other:?}"),
    };
    server_state
        .deliver_app_response(
            "session-app",
            &request_id,
            EngineToAppResponse::ListHostedPanes {
                result: Ok(boss_protocol::ListHostedPanesResult {
                    panes: hosted
                        .into_iter()
                        .map(|(run_id, slot_id)| boss_protocol::HostedPaneEntry {
                            run_id,
                            slot_id,
                            summary: None,
                            task_title: None,
                        })
                        .collect(),
                }),
            },
        )
        .await;
}

pub fn open_worker_escalation_attention(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    run_id: &str,
) -> String {
    server_state
        .work_db()
        .create_attention_item(boss_work_db::CreateAttentionItemInput {
            body_markdown: "worker declared an effort escalation".to_owned(),
            kind: boss_engine_storage_values::attention_kinds::WORKER_ESCALATION_ATTENTION_KIND.to_owned(),
            title: "effort escalation".to_owned(),
            execution_id: Some(run_id.to_owned()),
            resolved_at: None,
            status: None,
            work_item_id: None,
        })
        .expect("attention item must be creatable")
        .id
}

pub fn attention_status(
    server_state: &dyn crate::worker_fixture::WorkerFixture,
    run_id: &str,
    attention_id: &str,
) -> String {
    server_state
        .work_db()
        .list_attention_items(run_id)
        .expect("attention items must be listable")
        .into_iter()
        .find(|item| item.id == attention_id)
        .expect("the attention item must still exist")
        .status
}
