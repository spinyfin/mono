//! Which file holds a work item's document, for readers that name only the
//! item. The caller never supplies a repo, path or ref.

use boss_protocol::ProjectDesignDocState;

use crate::products_design::resolve_task_doc_pointer;
use crate::*;

/// The skip reason recorded on a root whose pull request only changes documents.
pub const DOC_ONLY_GUIDE_SKIP_REASON: &str = "No guide: doc-only PR";

/// Where to read a work item's document from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkItemDocumentSource {
    Resolved {
        repo_remote_url: String,
        path: String,
        git_ref: String,
    },
    /// The item has a document link that cannot be followed.
    Broken { reason: String },
}

impl WorkDb {
    /// The document of `work_item_id`'s chain root, from the same task
    /// document link as `Task::doc_link_state`. `None` when the item does not
    /// exist or has no document.
    ///
    /// The ref is the link's branch (the PR head) until the work is merged,
    /// and `HEAD` (the default branch) afterwards, because the head branch is
    /// usually deleted by then.
    pub fn work_item_document_source(&self, work_item_id: &str) -> Result<Option<WorkItemDocumentSource>> {
        let conn = self.connect()?;
        let root_id = chain_root(&conn, work_item_id)?;
        let Some(status) = conn
            .query_row(
                "SELECT status FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
                [&root_id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let mut queries = 0;
        Ok(
            match resolve_task_doc_pointer(&conn, &root_id, |_| None, &mut queries)? {
                None | Some(ProjectDesignDocState::NotSet) => None,
                Some(ProjectDesignDocState::Broken { reason }) => Some(WorkItemDocumentSource::Broken { reason }),
                Some(ProjectDesignDocState::Resolved { resolved, .. }) => {
                    let merged = status == TaskStatus::Done.as_str()
                        || crate::merge::merge_evidence::read_current(&conn, &root_id)?.is_some();
                    let git_ref = if merged {
                        "HEAD".to_owned()
                    } else {
                        resolved.content_ref().to_owned()
                    };
                    Some(WorkItemDocumentSource::Resolved {
                        repo_remote_url: resolved.repo_remote_url,
                        path: resolved.path,
                        git_ref,
                    })
                }
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{create_active_chore, create_product, open_db};

    fn with_doc(db: &WorkDb, product: &str, name: &str) -> String {
        let id = create_active_chore(db, product, name);
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'in_review', doc_branch = 'feature/doc', doc_path = 'docs/plan.md'
                 WHERE id = ?1",
                [&id],
            )
            .unwrap();
        id
    }

    fn resolved(git_ref: &str) -> Option<WorkItemDocumentSource> {
        Some(WorkItemDocumentSource::Resolved {
            repo_remote_url: "https://github.com/test/repo".to_owned(),
            path: "docs/plan.md".to_owned(),
            git_ref: git_ref.to_owned(),
        })
    }

    #[test]
    fn an_open_pull_request_reads_its_head_branch_and_finished_work_reads_the_default_branch() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let id = with_doc(&db, &product, "plan");

        assert_eq!(db.work_item_document_source(&id).unwrap(), resolved("feature/doc"));

        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET status = 'done' WHERE id = ?1", [&id])
            .unwrap();
        assert_eq!(db.work_item_document_source(&id).unwrap(), resolved("HEAD"));
    }

    #[test]
    fn merge_evidence_reads_the_default_branch_before_the_item_is_done() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let id = with_doc(&db, &product, "merged plan");
        let pr_url = "https://github.com/test/repo/pull/42";
        db.connect()
            .unwrap()
            .execute("UPDATE tasks SET pr_url = ?2 WHERE id = ?1", params![id, pr_url])
            .unwrap();
        assert_eq!(db.work_item_document_source(&id).unwrap(), resolved("feature/doc"));

        let mut conn = db.connect().unwrap();
        let tx = conn.transaction().unwrap();
        assert!(crate::merge::merge_evidence::record_in_tx(&tx, &id, pr_url, "2026-12-29T00:00:00Z").unwrap());
        tx.commit().unwrap();

        let status: String = conn
            .query_row("SELECT status FROM tasks WHERE id = ?1", [&id], |row| row.get(0))
            .unwrap();
        assert_eq!(status, "in_review");
        drop(conn);
        assert_eq!(db.work_item_document_source(&id).unwrap(), resolved("HEAD"));
    }

    #[test]
    fn a_revision_reads_the_document_of_its_chain_root() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let root = with_doc(&db, &product, "plan");
        let revision = create_active_chore(&db, &product, "follow-up");
        db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET kind = 'revision', parent_task_id = ?2 WHERE id = ?1",
                [&revision, &root],
            )
            .unwrap();

        assert_eq!(
            db.work_item_document_source(&revision).unwrap(),
            resolved("feature/doc")
        );
    }

    #[test]
    fn an_item_without_a_document_and_an_unknown_item_have_no_source() {
        let (_dir, db) = open_db();
        let product = create_product(&db);
        let id = create_active_chore(&db, &product, "code only");

        assert_eq!(db.work_item_document_source(&id).unwrap(), None);
        assert_eq!(db.work_item_document_source("task_missing").unwrap(), None);
    }
}
