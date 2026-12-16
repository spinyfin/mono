use super::*;
use crate::test_support::{create_product, create_ready_chore_execution, create_test_chore, open_db};

fn sql(db: &WorkDb, statement: &str, params: impl rusqlite::Params) {
    db.connect().unwrap().execute(statement, params).unwrap();
}

/// A run records both the head it contributed at Stop and the head it left the
/// PR at; the latter is what a later push is compared with, and between runs
/// finishing in the same second the later one wins.
#[test]
fn the_baseline_is_the_last_head_the_newest_review_fix_left() {
    let (_dir, db) = open_db();
    let product = create_product(&db);
    let root = create_test_chore(&db, &product, "root");
    let publish = |name: &str, contributed: &str, after: &str| {
        let revision = create_test_chore(&db, &product, name);
        let execution = create_ready_chore_execution(&db, &revision.id);
        sql(
            &db,
            "UPDATE tasks SET kind = 'revision', parent_task_id = ?2, created_via = 'pr_review:exec' WHERE id = ?1",
            params![revision.id, root.id],
        );
        sql(
            &db,
            "UPDATE work_executions SET kind = 'revision_implementation', finished_at = '100',
                 pr_head_before = 'reviewed', revision_stop_contributed_head = ?2, pr_head_after = ?3
             WHERE id = ?1",
            params![execution.id, contributed, after],
        );
    };

    publish("first", "a-contributed", "z-after");
    assert_eq!(
        db.unreviewed_review_fix_head(&root.id).unwrap().as_deref(),
        Some("z-after")
    );
    for head in ["a-contributed", "z-after"] {
        assert!(db.review_fix_published_head(&root.id, head).unwrap(), "{head}");
    }
    assert!(!db.review_fix_published_head(&root.id, "reviewed").unwrap());

    publish("second", "", "zz-later");
    assert_eq!(
        db.unreviewed_review_fix_head(&root.id).unwrap().as_deref(),
        Some("zz-later")
    );
}
