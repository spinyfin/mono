//! Resolving a revision's doc comments when its review hold releases.
//!
//! A comment sent to a revision ("Revision" on a doc comment) moves to
//! `in_revision` with `revise_task_id` naming that revision. It is meant to
//! resolve once the revision's commit has landed on the chain root's PR: the
//! moment the revision reaches `in_review`.
//!
//! [`crate::WorkDb::record_worker_pr_completion`] resolves them when the
//! completion itself writes `in_review`. A revision whose push is reviewed
//! does not go there directly: its completion holds it `active`
//! (`PendingReview`), and the review decision on that push later advances it
//! to `in_review` through the hold-release writes in `pr_flow`. Those writes
//! did not touch comments, so the comments stayed `in_revision` until the
//! chain root's PR merged. This module is the comment half of that release.
//!
//! Only a revision whose latest implementation run completed counts as
//! landed. A revision that failed or was cancelled leaves its comments
//! `in_revision`, and a PR that later closes unmerged reopens them through
//! `reopen_comments_for_closed_unmerged_pr` as before.
//!
//! Releases that happened before the release writes resolved comments are
//! repaired once, at engine startup, by
//! [`crate::WorkDb::backfill_released_revision_comments`].

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::WorkDb;
use crate::comments::{self, CommentReconcileOutcome};

/// `metadata` key mirroring the `resolve_comments_on_review_release` engine
/// flag. Absent, or anything other than `"false"`, means on.
pub(crate) const RESOLVE_COMMENTS_ON_REVIEW_RELEASE_KEY: &str = "resolve_comments_on_review_release";

/// `metadata` key recording that the startup backfill has run.
const BACKFILL_DONE_KEY: &str = "released_revision_comments_backfilled";

fn enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [RESOLVE_COMMENTS_ON_REVIEW_RELEASE_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref().map(str::trim) != Some("false"))
}

/// Resolve the comments `task_id` claimed, after a hold-release write has
/// just moved it to `in_review`. A no-op unless `task_id` is a live
/// `in_review` revision whose latest implementation run completed. Returns
/// the number of comments resolved.
pub(crate) fn resolve_after_review_release_in_tx(conn: &Connection, task_id: &str, now: &str) -> Result<usize> {
    if !enabled(conn)? {
        return Ok(0);
    }
    let landed: bool = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM tasks t
             WHERE t.id = ?1
               AND t.kind = 'revision'
               AND t.status = 'in_review'
               AND t.deleted_at IS NULL
               AND (
                   SELECT we.status FROM work_executions we
                   WHERE we.work_item_id = t.id
                     AND we.kind = 'revision_implementation'
                   ORDER BY we.created_at DESC, we.id DESC
                   LIMIT 1
               ) = 'completed'
         )",
        [task_id],
        |row| row.get(0),
    )?;
    if !landed {
        return Ok(0);
    }
    comments::reconcile_comments_for_task(conn, task_id, CommentReconcileOutcome::Resolved, now)
}

impl WorkDb {
    /// Resolve the comments left `in_revision` by revisions that were already
    /// released to `in_review` without resolving them. Applies the same
    /// eligibility as a live release, so held, failed and cancelled
    /// revisions keep their comments.
    ///
    /// Runs once per database: a `metadata` marker is written in the same
    /// transaction. While the kill switch is off nothing is changed and no
    /// marker is written. Returns the number of comments resolved.
    pub fn backfill_released_revision_comments(&self) -> Result<usize> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let done: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM metadata WHERE key = ?1)",
            [BACKFILL_DONE_KEY],
            |row| row.get(0),
        )?;
        if done || !enabled(&tx)? {
            return Ok(0);
        }
        let task_ids = tx
            .prepare(
                "SELECT DISTINCT revise_task_id FROM work_comments
                 WHERE status = 'in_revision' AND revise_task_id IS NOT NULL",
            )?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let now = boss_engine_utils::epoch_time::now_epoch_secs().to_string();
        let mut resolved = 0;
        for task_id in task_ids {
            resolved += resolve_after_review_release_in_tx(&tx, &task_id, &now)?;
        }
        tx.execute(
            "INSERT INTO metadata (key, value) VALUES (?1, ?2)",
            [BACKFILL_DONE_KEY, &now],
        )?;
        tx.commit()?;
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::RESOLVE_COMMENTS_ON_REVIEW_RELEASE_KEY;
    use crate::revise_doc::tests::{
        make_comment, mem_db, open_checker, seed_design_owned_artifact, submit_revision_plan,
    };
    use crate::{
        ExecutionKind, RequestExecutionInput, ReviseDocInput, ReviseDocOutcome, WorkDb, WorkItem,
        WorkerPrCompletionTarget,
    };
    use boss_protocol::{TaskStatus, WorkItemPatch};

    const PR_URL: &str = "https://github.com/o/r/pull/1";

    struct Fixture {
        db: WorkDb,
        design_id: String,
        comment_id: String,
        revision_id: String,
        execution_id: String,
    }

    /// A design doc on an open PR with one comment sent to a revision, and
    /// that revision's implementation run started.
    fn comment_sent_to_running_revision() -> Fixture {
        let db = mem_db();
        let (design, artifact_id) = seed_design_owned_artifact(&db);
        db.update_work_item(
            &design.id,
            WorkItemPatch {
                status: Some("in_review".to_owned()),
                pr_url: Some(PR_URL.to_owned()),
                ..WorkItemPatch::default()
            },
        )
        .unwrap();
        let comment = make_comment(&db, &artifact_id, "alpha");
        db.set_comment_intent(&comment.id, "revision", 0.9).unwrap();
        let outcome = db
            .revise_doc(
                ReviseDocInput::builder()
                    .artifact_kind("pr_doc")
                    .artifact_id(artifact_id)
                    .build(),
                &open_checker(),
            )
            .unwrap();
        let ReviseDocOutcome::Created { task_id, task_kind, .. } = outcome else {
            panic!("expected Created, got {outcome:?}");
        };
        assert_eq!(task_kind, "revision");
        let exec = db
            .request_execution(RequestExecutionInput::builder().work_item_id(task_id.clone()).build())
            .unwrap();
        assert_eq!(exec.kind, ExecutionKind::RevisionImplementation);
        db.start_execution_run(&exec.id, "agent", "repo", "lease", "ws", "/tmp/ws")
            .unwrap();
        assert_eq!(comment_status(&db, &comment.id), "in_revision");
        Fixture {
            db,
            design_id: design.id,
            comment_id: comment.id,
            revision_id: task_id,
            execution_id: exec.id,
        }
    }

    /// The revision's run pushes and completes, and the engine holds the
    /// revision while that push is reviewed.
    fn complete_held_for_review(f: &Fixture) {
        submit_revision_plan(&f.db, &f.design_id, &f.execution_id, &f.revision_id, PR_URL);
        f.db.record_worker_pr_completion(
            &f.execution_id,
            PR_URL,
            None,
            None,
            WorkerPrCompletionTarget::PendingReview,
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(task_status(&f.db, &f.revision_id), TaskStatus::Active);
    }

    fn comment_status(db: &WorkDb, comment_id: &str) -> String {
        db.get_comment(comment_id).unwrap().unwrap().status
    }

    fn task_status(db: &WorkDb, task_id: &str) -> TaskStatus {
        let WorkItem::Task(task) = db.get_work_item(task_id).unwrap() else {
            panic!("expected a task work item");
        };
        task.status
    }

    #[test]
    fn comment_resolves_when_review_releases_the_revision_that_applied_it() {
        let f = comment_sent_to_running_revision();
        complete_held_for_review(&f);
        // Held for review: the push is not accepted yet.
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");

        assert!(f.db.release_review_hold(&f.revision_id, None).unwrap());

        assert_eq!(task_status(&f.db, &f.revision_id), TaskStatus::InReview);
        let comment = f.db.get_comment(&f.comment_id).unwrap().unwrap();
        assert_eq!(comment.status, "resolved");
        assert_eq!(comment.revise_task_id.as_deref(), Some(f.revision_id.as_str()));
    }

    #[test]
    fn comment_stays_in_revision_when_the_revision_run_was_cancelled() {
        let f = comment_sent_to_running_revision();
        f.db.cancel_execution(&f.execution_id).unwrap();
        // Put the row in the held shape so the release write itself matches:
        // only the run's outcome differs from the landed case.
        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE tasks SET status = 'active', pr_url = ?2 WHERE id = ?1",
                rusqlite::params![f.revision_id, PR_URL],
            )
            .unwrap();

        assert!(f.db.release_review_hold(&f.revision_id, None).unwrap());

        assert_eq!(task_status(&f.db, &f.revision_id), TaskStatus::InReview);
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");
    }

    #[test]
    fn kill_switch_off_leaves_comment_in_revision_after_release() {
        let f = comment_sent_to_running_revision();
        f.db.set_metadata(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_KEY, "false")
            .unwrap();
        complete_held_for_review(&f);

        assert!(f.db.release_review_hold(&f.revision_id, None).unwrap());

        assert_eq!(task_status(&f.db, &f.revision_id), TaskStatus::InReview);
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");
    }

    /// A release with the kill switch off leaves the state that releases
    /// left before they resolved comments: `in_review`, run completed,
    /// comment still `in_revision`.
    fn released_without_resolving() -> Fixture {
        let f = comment_sent_to_running_revision();
        f.db.set_metadata(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_KEY, "false")
            .unwrap();
        complete_held_for_review(&f);
        assert!(f.db.release_review_hold(&f.revision_id, None).unwrap());
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");
        f
    }

    #[test]
    fn backfill_resolves_already_released_comments_only_once() {
        let f = released_without_resolving();
        // Off: nothing changes, and the one run is not used up.
        assert_eq!(f.db.backfill_released_revision_comments().unwrap(), 0);
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");

        f.db.set_metadata(RESOLVE_COMMENTS_ON_REVIEW_RELEASE_KEY, "true")
            .unwrap();
        assert_eq!(f.db.backfill_released_revision_comments().unwrap(), 1);
        assert_eq!(comment_status(&f.db, &f.comment_id), "resolved");

        f.db.connect()
            .unwrap()
            .execute(
                "UPDATE work_comments SET status = 'in_revision' WHERE id = ?1",
                [&f.comment_id],
            )
            .unwrap();
        assert_eq!(f.db.backfill_released_revision_comments().unwrap(), 0);
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");
    }

    #[test]
    fn backfill_leaves_a_revision_still_held_for_review_alone() {
        let f = comment_sent_to_running_revision();
        complete_held_for_review(&f);

        assert_eq!(f.db.backfill_released_revision_comments().unwrap(), 0);
        assert_eq!(comment_status(&f.db, &f.comment_id), "in_revision");
    }
}
