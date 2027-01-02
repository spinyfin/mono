//! Phone `BoardService` work-item documents: the `WorkItem` fields, the stream
//! chunks, and the sentences a person reads when something is missing.
//!
//! This module does not query storage or GitHub.

use boss_protocol_client::v1::{WorkItem, WorkItemDocument, WorkItemDocumentChunk};
use boss_work_db::{DOC_ONLY_GUIDE_SKIP_REASON, WorkItemDocumentSource};
use tonic::Status;

/// Markdown fragment size for `GetWorkItemDocumentStream`, matching review guides.
pub const WORK_ITEM_DOCUMENT_CHUNK_BYTES: usize = 64 * 1024;

/// Longest slice of a stored generation error repeated to a person.
const MAX_REASON_DETAIL_CHARS: usize = 300;

/// Set `WorkItem.document` and `WorkItem.review_guide_absence_reason`.
///
/// `root` is the chain root's derived task, which carries the review-guide
/// state. A broken link still counts as a document, so the phone asks for it
/// and can say why it cannot be read.
pub fn attach_work_item_document(
    item: &mut WorkItem,
    source: Option<&WorkItemDocumentSource>,
    root: &boss_protocol::Task,
) {
    item.document = source.map(|source| WorkItemDocument {
        path: match source {
            WorkItemDocumentSource::Resolved { path, .. } => path.clone(),
            WorkItemDocumentSource::Broken { .. } => String::new(),
        },
    });
    item.review_guide_absence_reason = review_guide_absence_reason(root);
}

/// Why there is no review guide, in plain words, when the engine recorded a
/// reason. `None` while one can be read, is being written, or was never
/// requested.
fn review_guide_absence_reason(root: &boss_protocol::Task) -> Option<String> {
    if root.review_guide_readable_version_id.is_some() {
        return None;
    }
    if let Some(reason) = root.review_guide_skip_reason.as_deref() {
        return Some(if reason == DOC_ONLY_GUIDE_SKIP_REASON {
            "No review guide was written because this pull request only changes documents.".to_owned()
        } else {
            reason.to_owned()
        });
    }
    if root.review_guide_lifecycle.as_deref() != Some("failed") {
        return None;
    }
    let detail: String = root
        .review_guide_error
        .as_deref()
        .and_then(|error| error.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or_default()
        .chars()
        .take(MAX_REASON_DETAIL_CHARS)
        .collect();
    Some(if detail.is_empty() {
        "The review guide could not be written.".to_owned()
    } else {
        format!("The review guide could not be written: {detail}")
    })
}

/// The item has no document. Not retryable.
pub fn no_document(work_item_id: &str) -> Box<Status> {
    Box::new(Status::not_found(format!("work item {work_item_id} has no document")))
}

/// The document exists but cannot be read now. `reason` is shown to a person.
pub fn unreadable(reason: impl Into<String>) -> Box<Status> {
    Box::new(Status::failed_precondition(reason.into()))
}

/// Split a document into `GetWorkItemDocumentStream` chunks.
pub fn chunks_from_markdown(markdown: String) -> Vec<WorkItemDocumentChunk> {
    let bytes = markdown.into_bytes();
    let total = bytes.len() as u64;
    if bytes.is_empty() {
        return vec![WorkItemDocumentChunk {
            eof: true,
            ..Default::default()
        }];
    }
    bytes
        .chunks(WORK_ITEM_DOCUMENT_CHUNK_BYTES)
        .enumerate()
        .map(|(index, fragment)| {
            let offset = index * WORK_ITEM_DOCUMENT_CHUNK_BYTES;
            WorkItemDocumentChunk {
                markdown_byte_len: if index == 0 { total } else { 0 },
                offset: offset as u64,
                markdown: fragment.to_vec(),
                eof: offset + fragment.len() == bytes.len(),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE;

    fn root() -> boss_protocol::Task {
        serde_json::from_value(serde_json::json!({
            "id": "task_root", "product_id": "prod", "kind": "chore", "name": "plan",
            "description": "", "status": "in_review", "created_at": "0", "updated_at": "0",
        }))
        .expect("minimal task")
    }

    #[test]
    fn rechecking_an_open_design_pr_hides_its_automatic_guide_on_the_phone() {
        use boss_work_db::test_support::{create_active_chore, create_product, open_db, review_guide_source_packet};
        use boss_work_db::{PrSourceCapturePersistOutcome, PrSourceCaptureTrigger, WorkItem as StoredItem};
        let (_dir, db) = open_db();
        let root = create_active_chore(&db, &create_product(&db), "design with questions");
        let mut packet = review_guide_source_packet("base", "head");
        packet.files = serde_json::from_value(serde_json::json!([
            {"path": "docs/designs/plan.md", "change_kind": "modified", "additions": 1, "deletions": 0},
            {"path": "docs/designs/plan.attentions.json", "change_kind": "modified", "additions": 1, "deletions": 0}
        ]))
        .unwrap();
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET pr_url = ?2 WHERE id = ?1",
                (&root, &packet.canonical_pr_url),
            )
            .unwrap();
        db.set_task_doc_pointer(
            &root,
            Some("https://github.com/acme/widget.git"),
            Some("design"),
            Some("docs/designs/plan.md"),
        )
        .unwrap();
        // Capture and generate under the earlier rule, as an already-open PR did.
        let PrSourceCapturePersistOutcome::Stored(capture) = db
            .persist_pr_review_guide_source_capture(&root, 1, PrSourceCaptureTrigger::Creation, &packet)
            .unwrap()
        else {
            panic!("capture expected")
        };
        db.connect()
            .unwrap()
            .execute(
                "UPDATE pr_review_guide_source_comparisons SET doc_only = 0 WHERE id = ?1",
                [&capture.comparison_id],
            )
            .unwrap();
        let attempt = db
            .create_automatic_pr_review_guide_attempt(&capture.series_id, &capture.comparison_id)
            .unwrap();
        db.publish_pr_review_guide_version(&attempt.id, "# Old automatic guide", "raw")
            .unwrap();
        let StoredItem::Chore(before) = db.get_work_item(&root).unwrap() else {
            panic!("chore expected")
        };
        assert!(before.review_guide_readable_version_id.is_some());
        db.persist_pr_review_guide_source_capture(&root, 2, PrSourceCaptureTrigger::Poller, &packet)
            .unwrap();
        let StoredItem::Chore(after) = db.get_work_item(&root).unwrap() else {
            panic!("chore expected")
        };
        assert!(after.review_guide_readable_version_id.is_none());
        assert_eq!(
            after.review_guide_skip_reason.as_deref(),
            Some(DOC_ONLY_GUIDE_SKIP_REASON)
        );
        let source = db.work_item_document_source(&root).unwrap();
        let mut phone = WorkItem::default();
        attach_work_item_document(&mut phone, source.as_ref(), &after);
        assert_eq!(phone.document.unwrap().path, "docs/designs/plan.md");
        assert_eq!(
            phone.review_guide_absence_reason.as_deref(),
            Some("No review guide was written because this pull request only changes documents.")
        );
    }

    #[test]
    fn a_document_larger_than_the_unary_limit_arrives_whole_in_small_chunks() {
        let markdown = "é".repeat(TONIC_DEFAULT_MAX_RECV_MESSAGE_SIZE);
        let chunks = chunks_from_markdown(markdown.clone());

        assert_eq!(chunks[0].markdown_byte_len, markdown.len() as u64);
        let mut assembled = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            assert!(chunk.markdown.len() <= WORK_ITEM_DOCUMENT_CHUNK_BYTES);
            assert_eq!(chunk.offset, assembled.len() as u64);
            assert_eq!(chunk.eof, index == chunks.len() - 1);
            assembled.extend_from_slice(&chunk.markdown);
        }
        assert_eq!(String::from_utf8(assembled).unwrap(), markdown);
    }

    #[test]
    fn an_empty_document_is_one_final_chunk() {
        let chunks = chunks_from_markdown(String::new());
        assert_eq!(chunks.len(), 1);
        assert!(chunks[0].eof);
    }

    #[test]
    fn a_skipped_guide_is_explained_in_plain_words() {
        let mut task = root();
        task.review_guide_skip_reason = Some(DOC_ONLY_GUIDE_SKIP_REASON.to_owned());
        assert_eq!(
            review_guide_absence_reason(&task).unwrap(),
            "No review guide was written because this pull request only changes documents."
        );

        task.review_guide_skip_reason = Some("No guide: pull request too large".to_owned());
        assert_eq!(
            review_guide_absence_reason(&task).unwrap(),
            "No guide: pull request too large"
        );
    }

    #[test]
    fn a_failed_guide_gives_the_first_line_of_its_error() {
        let mut task = root();
        task.review_guide_lifecycle = Some("failed".to_owned());
        task.review_guide_error = Some("\nthe model reply was empty\nstack".to_owned());
        assert_eq!(
            review_guide_absence_reason(&task).unwrap(),
            "The review guide could not be written: the model reply was empty"
        );

        task.review_guide_readable_version_id = Some("ver".to_owned());
        assert_eq!(review_guide_absence_reason(&task), None);
    }

    #[test]
    fn a_guide_being_written_has_no_absence_reason() {
        let mut task = root();
        task.review_guide_lifecycle = Some("generating".to_owned());
        assert_eq!(review_guide_absence_reason(&task), None);
    }

    #[test]
    fn a_broken_link_is_still_offered_and_no_link_is_not() {
        let mut item = WorkItem::default();
        let broken = WorkItemDocumentSource::Broken {
            reason: "no repo".to_owned(),
        };
        attach_work_item_document(&mut item, Some(&broken), &root());
        assert!(item.document.is_some());
        attach_work_item_document(&mut item, None, &root());
        assert!(item.document.is_none());
    }
}
