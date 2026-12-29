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
         CREATE TRIGGER IF NOT EXISTS design_instruction_comment_edit AFTER UPDATE OF body ON work_comments
         WHEN OLD.body IS NOT NEW.body BEGIN
             INSERT OR IGNORE INTO design_instruction_edits
             SELECT reference FROM design_instruction_snapshots
             WHERE json_extract(reference, '$.kind') = 'design_comment'
               AND json_extract(reference, '$.comment_id') = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS design_instruction_question_edit AFTER UPDATE OF question_json, answer_json ON operator_questions
         WHEN OLD.question_json IS NOT NEW.question_json OR OLD.answer_json IS NOT NEW.answer_json BEGIN
             INSERT OR IGNORE INTO design_instruction_edits
             SELECT reference FROM design_instruction_snapshots
             WHERE json_extract(reference, '$.kind') = 'question_answer'
               AND json_extract(reference, '$.question_id') = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS design_instruction_attention_edit AFTER UPDATE OF prompt_text, choice_options, answer ON attentions
         WHEN OLD.prompt_text IS NOT NEW.prompt_text OR OLD.choice_options IS NOT NEW.choice_options OR OLD.answer IS NOT NEW.answer BEGIN
             INSERT OR IGNORE INTO design_instruction_edits
             SELECT reference FROM design_instruction_snapshots
             WHERE json_extract(reference, '$.kind') = 'question_answer'
               AND json_extract(reference, '$.question_id') = NEW.id;
         END;
         CREATE TRIGGER IF NOT EXISTS design_instruction_work_item_edit AFTER UPDATE OF description ON tasks
         WHEN OLD.description IS NOT NEW.description BEGIN
             INSERT OR IGNORE INTO design_instruction_edits
             SELECT reference FROM design_instruction_snapshots
             WHERE json_extract(reference, '$.kind') = 'work_item_instruction'
               AND json_extract(reference, '$.work_item_id') = NEW.id;
         END;",
    )?;
    Ok(())
}
