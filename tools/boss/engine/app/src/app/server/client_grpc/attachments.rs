//! Stored attachment reads for the board adapter.

use super::*;

impl AppBoardRuntime {
    pub(super) async fn load_attachments(
        &self,
        work_item_id: Option<&str>,
    ) -> Result<boss_client_grpc::ClientAttachments, Box<boss_client_grpc::Status>> {
        let runtime = self.clone();
        let work_item_id = work_item_id.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            let db = runtime.state.work_db.query_connection().map_err(|error| {
                tracing::error!(%error, "failed to open read connection for list_attachments");
                Box::new(boss_client_grpc::Status::internal("work database is unavailable"))
            })?;
            let attachments = match work_item_id {
                Some(ref_id) => {
                    let resolved_id = boss_client_operator::resolve_work_item_strict(&db, &ref_id)?;
                    db.list_work_attachments_for_work_item(&resolved_id).map_err(|error| {
                        tracing::error!(%error, work_item_id = %resolved_id, "failed to list attachments");
                        Box::new(boss_client_grpc::Status::internal("listing attachments failed"))
                    })?
                }
                None => db.list_all_work_attachments().map_err(|error| {
                    tracing::error!(%error, "failed to list all attachments");
                    Box::new(boss_client_grpc::Status::internal("listing attachments failed"))
                })?,
            };
            Ok(boss_client_grpc::ClientAttachments {
                attachments: attachments.iter().map(board_service::attachment_to_proto).collect(),
                next_offset: None,
            })
        })
        .await
        .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
    }
}

#[cfg(test)]
mod tests {
    use super::super::board_runtime_tests::test_runtime;
    use super::*;
    use crate::app::tests::test_server_state;

    #[tokio::test]
    async fn list_attachments_returns_all_scoped_by_short_id_and_rejects_unknown_ref() {
        let (state, _dir) = test_server_state();
        let product_id = boss_work_db::test_support::create_product(&state.work_db);
        let task_a = boss_work_db::test_support::create_test_chore(&state.work_db, &product_id, "Task A");
        let task_b = boss_work_db::test_support::create_test_chore(&state.work_db, &product_id, "Task B");
        let exec_a = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(task_a.id.clone())
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let exec_b = state
            .work_db
            .create_execution(
                boss_work_db::CreateExecutionInput::builder()
                    .work_item_id(task_b.id.clone())
                    .kind(boss_protocol::ExecutionKind::TaskImplementation)
                    .status(boss_protocol::ExecutionStatus::Running)
                    .build(),
            )
            .unwrap();
        let conn = state.work_db.connect().unwrap();
        for (id, exec_id, task_id, created_at) in [
            ("atc_app_1", &exec_a.id, &task_a.id, "1700000001"),
            ("atc_app_2", &exec_b.id, &task_b.id, "1700000002"),
        ] {
            conn.execute(
                "INSERT INTO work_attachments (
                     id, execution_id, work_item_id, caption, content_digest,
                     media_type, pixel_width, pixel_height, size_bytes, source_name,
                     created_at, reclaimed_at
                 ) VALUES (?1, ?2, ?3, 'shot', 'digest', 'png', 640, 480, 1024, 'shot.png', ?4, NULL)",
                rusqlite::params![id, exec_id, task_id, created_at],
            )
            .unwrap();
        }
        drop(conn);

        let (runtime, _changes_tx, _watch_rx) = test_runtime(&state);
        let all = runtime.list_attachments(None).await.unwrap();
        assert_eq!(all.attachments.len(), 2);

        let short_id = format!("T{}", task_a.short_id.expect("fixture chore has a short id"));
        let scoped = runtime.list_attachments(Some(&short_id)).await.unwrap();
        assert_eq!(scoped.attachments.len(), 1);
        assert_eq!(scoped.attachments[0].id, "atc_app_1");
        assert_eq!(scoped.attachments[0].work_item_id, task_a.id);

        let err = runtime.list_attachments(Some("task_does_not_exist")).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }
}
