//! Phone screenshot-evidence projection and streaming reads.
//!
//! `client-grpc` only sees the metadata and reader types; this module owns the
//! work-db queries and engine attachment-store lookup behind them.

use super::*;

impl AppBoardRuntime {
    /// Resolve any member of a revision family to its chain root, refusing
    /// unknown ids and non-task rows with the same vocabulary as GetWorkItem.
    fn screenshot_family_root(&self, work_item_id: &str) -> Result<String, Box<boss_client_grpc::Status>> {
        match self.state.work_db.get_work_item(work_item_id) {
            Ok(boss_protocol::WorkItem::Task(_) | boss_protocol::WorkItem::Chore(_)) => {}
            Ok(_) => {
                return Err(Box::new(boss_client_grpc::Status::not_found(format!(
                    "work item {work_item_id} is not a task or chore"
                ))));
            }
            Err(_) => {
                return Err(Box::new(boss_client_grpc::Status::not_found(format!(
                    "work item {work_item_id} not found"
                ))));
            }
        }
        Ok(self
            .state
            .work_db
            .get_revision_chain_root_task_id(work_item_id)
            .unwrap_or_else(|| work_item_id.to_owned()))
    }

    fn screenshot_metadata(
        &self,
        attachment: &boss_protocol::WorkAttachment,
        revision_seq: Option<u64>,
    ) -> board_service::ScreenshotMetadata {
        board_service::ScreenshotMetadata {
            screenshot_id: attachment.id.clone(),
            execution_id: attachment.execution_id.clone(),
            work_item_id: attachment.work_item_id.clone(),
            caption: attachment.caption.clone(),
            media_type: attachment.media_type.as_str().to_owned(),
            pixel_width: attachment.pixel_width,
            pixel_height: attachment.pixel_height,
            byte_len: attachment.size_bytes,
            source_name: attachment.source_name.clone(),
            created_at: attachment.created_at.clone(),
            reclaimed_at: attachment.reclaimed_at.clone(),
            revision_seq,
        }
    }

    fn screenshot_revision_projection(
        &self,
        root_id: &str,
    ) -> Result<boss_work_db::RevisionFamilyProjection, Box<boss_client_grpc::Status>> {
        self.state.work_db.revision_family_projection(root_id).map_err(|error| {
            tracing::error!(%error, root_id, "failed to project revision screenshot metadata");
            Box::new(boss_client_grpc::Status::internal("revision metadata is unavailable"))
        })
    }

    /// Whether `GetWorkItem` should report screenshot evidence for this
    /// item's revision family. False while the capability is off.
    pub(super) fn screenshots_available(&self, work_item_id: &str) -> bool {
        if !self.state.feature_flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
            return false;
        }
        let root_id = self
            .state
            .work_db
            .get_revision_chain_root_task_id(work_item_id)
            .unwrap_or_else(|| work_item_id.to_owned());
        match self.state.work_db.has_work_attachments_for_live_family(&root_id) {
            Ok(has_attachments) => has_attachments,
            Err(error) => {
                tracing::warn!(
                    root_task_id = %root_id,
                    work_item_id,
                    %error,
                    "screenshot availability unavailable for phone client"
                );
                false
            }
        }
    }

    pub(super) async fn list_screenshots(
        &self,
        work_item_id: &str,
    ) -> Result<board_service::WorkItemScreenshotsList, Box<boss_client_grpc::Status>> {
        if !self.state.feature_flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
            return Err(Box::new(boss_client_grpc::Status::unimplemented(
                "work-item-screenshots/1 is not available",
            )));
        }
        let runtime = self.clone();
        let work_item_id = work_item_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let root_id = runtime.screenshot_family_root(&work_item_id)?;
            let projection = runtime.screenshot_revision_projection(&root_id)?;
            let current_revision_seq = projection.current_revision_seq;
            let revision_seqs: std::collections::HashMap<String, u64> = projection.revision_seqs.into_iter().collect();
            let attachments = runtime
                .state
                .work_db
                .list_work_attachments_for_live_family(&root_id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id, "failed to list screenshots for client gRPC");
                    Box::new(boss_client_grpc::Status::internal("screenshot storage is unavailable"))
                })?;
            let screenshots = attachments
                .iter()
                .map(|attachment| {
                    let seq = revision_seqs.get(&attachment.work_item_id).copied();
                    runtime.screenshot_metadata(attachment, seq)
                })
                .collect();
            Ok(board_service::WorkItemScreenshotsList {
                root_id,
                current_revision_seq: Some(current_revision_seq),
                screenshots,
            })
        })
        .await
        .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
    }

    pub(super) async fn get_screenshot(
        &self,
        work_item_id: &str,
        screenshot_id: &str,
    ) -> Result<board_service::ScreenshotContent, Box<boss_client_grpc::Status>> {
        if !self.state.feature_flags.is_enabled(CLIENT_WORK_ITEM_SCREENSHOTS_FLAG) {
            return Err(Box::new(boss_client_grpc::Status::unimplemented(
                "work-item-screenshots/1 is not available",
            )));
        }
        let runtime = self.clone();
        let work_item_id = work_item_id.to_owned();
        let screenshot_id = screenshot_id.to_owned();
        tokio::task::spawn_blocking(move || {
            let root_id = runtime.screenshot_family_root(&work_item_id)?;
            let attachments = runtime
                .state
                .work_db
                .list_work_attachments_for_live_family(&root_id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id, "failed to look up screenshot for client gRPC");
                    Box::new(boss_client_grpc::Status::internal("screenshot storage is unavailable"))
                })?;
            let attachment = attachments
                .into_iter()
                .find(|attachment| attachment.id == screenshot_id)
                .ok_or_else(|| {
                    Box::new(boss_client_grpc::Status::not_found(
                        "screenshot not found for this work item",
                    ))
                })?;
            if attachment.is_reclaimed() {
                return Err(Box::new(boss_client_grpc::Status::failed_precondition(
                    "screenshot was removed by retention",
                )));
            }
            let revision_seq = runtime
                .screenshot_revision_projection(&root_id)?
                .revision_seq(&attachment.work_item_id);
            let metadata = runtime.screenshot_metadata(&attachment, revision_seq);
            let path = runtime
                .state
                .attachment_store
                .blob_path(&attachment.content_digest, attachment.media_type);
            let file = std::fs::File::open(&path).map_err(|error| {
                if error.kind() == std::io::ErrorKind::NotFound {
                    Box::new(boss_client_grpc::Status::not_found(
                        "screenshot bytes are missing from the engine store",
                    ))
                } else {
                    tracing::warn!(%error, screenshot_id = %metadata.screenshot_id, "failed to open screenshot blob");
                    Box::new(boss_client_grpc::Status::internal("screenshot bytes could not be read"))
                }
            })?;
            Ok(board_service::ScreenshotContent {
                screenshot: metadata,
                reader: Box::new(file),
            })
        })
        .await
        .map_err(|error| Box::new(boss_client_grpc::Status::internal(error.to_string())))?
    }
}
