//! Names the affected items in board journal rows that used to carry none.
//!
//! A journal row without an item id means "anything may have changed", so the
//! board answers it with a complete rebuild. These tables always knew which
//! item a write belongs to; their triggers just did not say so. Each trigger
//! records its own row's id as well, because retained collections and card
//! provenance refer to it. Ids that are not cards cost the board nothing.
use super::*;

pub(crate) const MIGRATION_ID: &str = "20261231_2215_board_journal_scope";

/// Tables whose journal rows named no item before [`MIGRATION_ID`]. Turning
/// `scoped_board_refresh` off treats their changes as board-wide again.
pub(crate) const SCOPED_SOURCES: &[(&str, &[&str])] = &[
    ("projects", &["{row}.id"]),
    ("ideas", &["{row}.id", "{row}.graduated_to_id"]),
    (
        "work_item_dependencies",
        &["{row}.dependent_id", "{row}.prerequisite_id"],
    ),
    (
        "work_attention_items",
        &[
            "{row}.id",
            "{row}.work_item_id",
            "(SELECT work_item_id FROM work_executions WHERE id = {row}.execution_id)",
            "(SELECT work_item_id FROM work_executions WHERE id = {row}.source_execution_id)",
        ],
    ),
    (
        "attention_groups",
        &[
            "{row}.id",
            "{row}.association_project_id",
            "{row}.association_task_id",
            "{row}.source_task_id",
        ],
    ),
    (
        "attentions",
        &[
            "{row}.id",
            "{row}.group_id",
            "{row}.linked_work_item_id",
            "(SELECT association_task_id FROM attention_groups WHERE id = {row}.group_id)",
            "(SELECT source_task_id FROM attention_groups WHERE id = {row}.group_id)",
        ],
    ),
    ("planner_runs", &["{row}.id", "{row}.project_id"]),
    (
        "pr_review_batches",
        &[
            "{row}.id",
            "{row}.cycle_root_id",
            "{row}.producing_work_item_id",
            "{row}.final_verdict_proposal_id",
        ],
    ),
    // Only an automation's name reaches the board, through card provenance.
    ("automations", &["{row}.id"]),
];

/// Trigger name suffix, the event it fires on, and the rows it can read.
type Operation = (&'static str, &'static str, &'static [&'static str]);

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let mut sql = String::new();
    for (table, ids) in SCOPED_SOURCES {
        let (prefix, operations): (String, &[Operation]) = if *table == "automations" {
            (
                "board_changes_automations_provenance".into(),
                &[
                    ("UPDATE", "UPDATE OF id, name", &["OLD", "NEW"]),
                    ("DELETE", "DELETE", &["OLD"]),
                ],
            )
        } else {
            (
                format!("board_changes_{table}"),
                &[
                    ("INSERT", "INSERT", &["NEW"]),
                    ("UPDATE", "UPDATE", &["OLD", "NEW"]),
                    ("DELETE", "DELETE", &["OLD"]),
                ],
            )
        };
        for (operation, event, rows) in operations {
            // UNION also removes duplicates, so an update that keeps its
            // owner journals that owner once.
            let affected = rows
                .iter()
                .flat_map(|row| ids.iter().map(move |id| format!("SELECT {}", id.replace("{row}", row))))
                .collect::<Vec<_>>()
                .join(" UNION ");
            sql.push_str(&format!(
                "DROP TRIGGER IF EXISTS {prefix}_{operation};
                 CREATE TRIGGER {prefix}_{operation} AFTER {event} ON {table} BEGIN
                     INSERT INTO board_changes(item_id, source)
                     SELECT value, '{table}' FROM (
                         WITH affected(value) AS ({affected}) SELECT value FROM affected
                     ) WHERE value IS NOT NULL;
                 END;\n"
            ));
        }
    }
    // Board-wide settings stay board-wide, but writing the value a setting
    // already has changes nothing.
    let keys = "('pr_review_verdicts_since', 'work_item_provenance', 'dispatch_paused', \
                'dispatch_paused_origin', 'dispatch_paused_scope')";
    sql.push_str(&format!(
        "DROP TRIGGER IF EXISTS board_changes_metadata_UPDATE;
         CREATE TRIGGER board_changes_metadata_UPDATE AFTER UPDATE ON metadata
         WHEN (OLD.key IN {keys} OR NEW.key IN {keys})
              AND (OLD.key IS NOT NEW.key OR OLD.value IS NOT NEW.value)
         BEGIN INSERT INTO board_changes(source) VALUES ('metadata'); END;"
    ));
    conn.execute_batch(&sql)?;
    Ok(())
}
