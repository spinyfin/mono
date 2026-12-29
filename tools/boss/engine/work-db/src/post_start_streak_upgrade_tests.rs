//! Query-plan coverage for post-start streak reset-boundary recovery.
use super::*;

#[test]
fn reset_boundary_recovery_seeks_terminals_by_sequence_without_statistics() {
    let fx = fx();
    let conn = fx.db.connect().unwrap();
    // A long-lived database has statistics for `work_executions` (here 54,192
    // rows over seven statuses) but none for the streak tables, which were
    // created after its last `ANALYZE`. The planner reads only these numbers,
    // so they stand in for the history itself.
    conn.execute_batch(
        "DELETE FROM sqlite_stat1;
         INSERT INTO sqlite_stat1 VALUES
             ('work_executions', 'work_executions_ready_idx', '54192 7742 7742 1'),
             ('work_executions', 'sqlite_autoindex_work_executions_1', '54192 1');
         ANALYZE sqlite_schema;",
    )
    .unwrap();
    let plan = conn
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {}",
            super::super::schema::reset_boundaries_sql()
        ))
        .unwrap()
        .query_map([], |row| row.get::<_, String>(3))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let step = |prefix: &str| {
        plan.iter()
            .position(|line| line.starts_with(prefix))
            .unwrap_or_else(|| panic!("no `{prefix}` step in {plan:#?}"))
    };
    let terminals = step("SEARCH t ");
    let executions = step("SEARCH x ");
    assert_eq!(
        plan[terminals], "SEARCH t USING INTEGER PRIMARY KEY (rowid>? AND rowid<?)",
        "{plan:#?}"
    );
    assert_eq!(
        plan[executions], "SEARCH x USING INDEX sqlite_autoindex_work_executions_1 (id=?)",
        "{plan:#?}"
    );
    assert!(terminals < executions, "terminals must drive the join: {plan:#?}");
}
