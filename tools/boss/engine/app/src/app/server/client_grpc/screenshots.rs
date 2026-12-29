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

    /// Creation-order R-numbers for a family (root is omitted; first
    /// revision is 1). Independent of board merge-folding on `get_work_item`.
    fn family_revision_seqs(&self, root_id: &str) -> Vec<(String, u64)> {
        let Ok(boss_protocol::WorkItem::Task(root) | boss_protocol::WorkItem::Chore(root)) =
            self.state.work_db.get_work_item(root_id)
        else {
            return Vec::new();
        };
        let Ok(revisions) = self
            .state
            .work_db
            .list_revisions(&root.product_id, None, false, Some(root_id))
        else {
            return Vec::new();
        };
        revisions
            .into_iter()
            .enumerate()
            .map(|(index, revision)| (revision.id, (index + 1) as u64))
            .collect()
    }

    fn revision_seq_for(&self, root_id: &str, work_item_id: &str) -> Option<u64> {
        self.family_revision_seqs(root_id)
            .into_iter()
            .find(|(id, _)| id == work_item_id)
            .map(|(_, seq)| seq)
    }

    /// True when this revision has actually run: a `revision_implementation`
    /// execution that left the pre-run queue (ready / waiting-dependency /
    /// claimed) and has a start timestamp. A queued second revision is born
    /// with a `waiting_dependency` row and must not move `current_revision_seq`.
    fn revision_has_run(&self, work_item_id: &str) -> bool {
        self.state
            .work_db
            .list_executions(Some(work_item_id))
            .ok()
            .is_some_and(|executions| {
                executions.iter().any(|execution| {
                    execution.kind == boss_protocol::ExecutionKind::RevisionImplementation
                        && execution.started_at.is_some()
                        && !execution.status.is_pre_run()
                })
            })
    }

    fn current_revision_seq_for(&self, root_id: &str) -> u64 {
        self.family_revision_seqs(root_id)
            .into_iter()
            .filter(|(id, _)| self.revision_has_run(id))
            .map(|(_, seq)| seq)
            .max()
            .unwrap_or(0)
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
        self.state
            .work_db
            .list_work_attachments_for_chain(&root_id)
            .is_ok_and(|attachments| !attachments.is_empty())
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
            let current_revision_seq = runtime.current_revision_seq_for(&root_id);
            let family_seqs = runtime.family_revision_seqs(&root_id);
            let attachments = runtime
                .state
                .work_db
                .list_work_attachments_for_chain(&root_id)
                .map_err(|error| {
                    tracing::error!(%error, work_item_id, "failed to list screenshots for client gRPC");
                    Box::new(boss_client_grpc::Status::internal("screenshot storage is unavailable"))
                })?;
            let revision_seqs: std::collections::HashMap<String, u64> = family_seqs.into_iter().collect();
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
                .list_work_attachments_for_chain(&root_id)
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
            let revision_seq = runtime.revision_seq_for(&root_id, &attachment.work_item_id);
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
