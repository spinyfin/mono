use anyhow::Result;
use rusqlite::Connection;

pub fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS design_instruction_snapshots (
             sequence INTEGER PRIMARY KEY AUTOINCREMENT,
             reference TEXT NOT NULL UNIQUE,
             design_id TEXT,
             written_at INTEGER NOT NULL,
             snapshot TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS design_instruction_order ON design_instruction_snapshots(design_id, written_at, sequence);
         CREATE TABLE IF NOT EXISTS design_instruction_edits (reference TEXT PRIMARY KEY NOT NULL);
         CREATE TABLE IF NOT EXISTS work_item_instruction_refs (
             work_item_id TEXT NOT NULL,
             reference TEXT NOT NULL,
             PRIMARY KEY (work_item_id, reference)
         );
         CREATE TRIGGER IF NOT EXISTS design_instruction_immutable_update BEFORE UPDATE ON design_instruction_snapshots
         BEGIN SELECT RAISE(ABORT, 'instruction snapshots are immutable'); END;
         CREATE TRIGGER IF NOT EXISTS design_instruction_immutable_delete BEFORE DELETE ON design_instruction_snapshots
         BEGIN SELECT RAISE(ABORT, 'instruction snapshots are immutable'); END;
        ",
    )?;
    harden_tracking(conn)
}

/// Upgrade existing ledgers as well as fresh databases.
fn harden_tracking(conn: &Connection) -> Result<()> {
    for (name, table, columns, changed, kind, key) in [
        (
            "comment",
            "work_comments",
            "body",
            "OLD.body IS NOT NEW.body",
            "design_comment",
            "comment_id",
        ),
        (
            "question",
            "operator_questions",
            "question_json, answer_json",
            "OLD.question_json IS NOT NEW.question_json OR OLD.answer_json IS NOT NEW.answer_json",
            "question_answer",
            "question_id",
        ),
        (
            "attention",
            "attentions",
            "prompt_text, choice_options, answer",
            "OLD.prompt_text IS NOT NEW.prompt_text OR OLD.choice_options IS NOT NEW.choice_options OR OLD.answer IS NOT NEW.answer",
            "question_answer",
            "question_id",
        ),
        (
            "work_item",
            "tasks",
            "description",
            "OLD.description IS NOT NEW.description",
            "work_item_instruction",
            "work_item_id",
        ),
    ] {
        conn.execute_batch(&format!(
            "CREATE INDEX IF NOT EXISTS design_instruction_{key}_source ON design_instruction_snapshots(
                 json_extract(reference, '$.kind'), json_extract(reference, '$.{key}'));
             DROP TRIGGER IF EXISTS design_instruction_{name}_edit;
             CREATE TRIGGER design_instruction_{name}_edit AFTER UPDATE OF {columns} ON {table}
             WHEN ({changed}) AND COALESCE((SELECT value FROM metadata WHERE key = 'verified_design_instructions'), 'true') NOT IN ('false', 'off', '0')
             BEGIN
                 INSERT OR IGNORE INTO design_instruction_edits
                 SELECT reference FROM design_instruction_snapshots
                 WHERE json_extract(reference, '$.kind') = '{kind}'
                   AND json_extract(reference, '$.{key}') = NEW.id;
             END;"
        ))?;
    }
    // Invalidate once at the flag boundary, not on ordinary source writes.
    // Even an unobserved edit and revert during the gap stays detectable.
    for operation in ["INSERT", "UPDATE OF value"] {
        let suffix = if operation == "INSERT" { "insert" } else { "update" };
        let transition = if operation == "INSERT" {
            "1"
        } else {
            "OLD.value NOT IN ('false', 'off', '0')"
        };
        conn.execute_batch(&format!(
            "CREATE TRIGGER IF NOT EXISTS design_instruction_disable_{suffix} AFTER {operation} ON metadata
             WHEN NEW.key = 'verified_design_instructions' AND NEW.value IN ('false', 'off', '0') AND ({transition})
             BEGIN INSERT OR IGNORE INTO design_instruction_edits
                 SELECT reference FROM design_instruction_snapshots; END;"
        ))?;
    }
    // An upgrade during an already-disabled interval cannot recover edit history.
    conn.execute_batch(
        "INSERT OR IGNORE INTO design_instruction_edits
         SELECT reference FROM design_instruction_snapshots
         WHERE EXISTS(SELECT 1 FROM metadata WHERE key = 'verified_design_instructions' AND value IN ('false', 'off', '0'));"
    )?;
    Ok(())
}
