use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};

use crate::{InstructionAuthor, InstructionRef, InstructionRefusal, InstructionSnapshot, ResolvedInstruction};

pub fn is_enabled(conn: &Connection) -> Result<bool> {
    // Historical migrations can create work items before this migration runs.
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'design_instruction_snapshots')",
        [],
        |r| r.get::<_, bool>(0),
    )? {
        return Ok(false);
    }
    let raw: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [crate::FLAG], |r| r.get(0))
        .optional()?;
    Ok(!matches!(raw.as_deref(), Some("false" | "off" | "0")))
}

/// First observation wins, including an unverifiable first observation.
/// Re-observation can flag an edit but can never upgrade historical authorship.
pub fn capture(conn: &Connection, snapshot: &InstructionSnapshot) -> Result<()> {
    if !is_enabled(conn)? {
        return Ok(());
    }
    let reference = serde_json::to_string(&snapshot.reference)?;
    if let Some(previous) = read(conn, &snapshot.reference)? {
        if previous.snapshot.text != snapshot.text
            || previous.snapshot.context != snapshot.context
            || previous.snapshot.source_version != snapshot.source_version
        {
            conn.execute(
                "INSERT OR IGNORE INTO design_instruction_edits VALUES (?1)",
                [&reference],
            )?;
        }
        return Ok(());
    }
    conn.execute(
        "INSERT INTO design_instruction_snapshots(reference, design_id, written_at, snapshot) VALUES (?1, ?2, ?3, ?4)",
        params![
            reference,
            snapshot.design_id,
            snapshot.written_at,
            serde_json::to_string(snapshot)?
        ],
    )?;
    Ok(())
}

pub fn read(conn: &Connection, reference: &InstructionRef) -> Result<Option<ResolvedInstruction>> {
    let stored: Option<(String, bool)> = conn
        .query_row(
            "SELECT snapshot, EXISTS(SELECT 1 FROM design_instruction_edits e WHERE e.reference = s.reference)
         FROM design_instruction_snapshots s WHERE reference = ?1",
            [serde_json::to_string(reference)?],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    stored
        .map(|(json, source_edited)| {
            Ok(ResolvedInstruction {
                snapshot: serde_json::from_str(&json)?,
                source_edited,
            })
        })
        .transpose()
}

/// Captured answer events for this operator question or attention, oldest first.
pub fn answer_references_for_question(conn: &Connection, question_id: &str) -> Result<Vec<InstructionRef>> {
    let mut stmt = conn.prepare(
        "SELECT reference FROM design_instruction_snapshots
         WHERE json_extract(reference, '$.kind') = 'question_answer'
           AND json_extract(reference, '$.question_id') = ?1
         ORDER BY sequence",
    )?;
    stmt.query_map([question_id], |r| r.get::<_, String>(0))?
        .map(|row| Ok(serde_json::from_str(&row?)?))
        .collect()
}

fn latest_answer_reference(conn: &Connection, question_id: &str) -> Result<Option<InstructionRef>> {
    Ok(answer_references_for_question(conn, question_id)?.pop())
}

/// An omitted `answer_id` names the latest captured event for that question.
fn stored_reference(conn: &Connection, reference: &InstructionRef) -> Result<InstructionRef> {
    Ok(match reference {
        InstructionRef::QuestionAnswer {
            question_id,
            answer_id: None,
        } => latest_answer_reference(conn, question_id)?.unwrap_or_else(|| reference.clone()),
        _ => reference.clone(),
    })
}

/// Resolve captured evidence. The adapter must first check source existence
/// and observe its current contents. Storage/provider failures stay errors.
pub fn resolve(
    conn: &Connection,
    design_id: &str,
    reference: &InstructionRef,
) -> Result<Result<ResolvedInstruction, InstructionRefusal>> {
    if !is_enabled(conn)? {
        return Ok(Err(InstructionRefusal::AuthorNotVerifiable));
    }
    let reference = stored_reference(conn, reference)?;
    let Some(record) = read(conn, &reference)? else {
        return Ok(Err(InstructionRefusal::Missing));
    };
    if record.snapshot.design_id.as_deref() != Some(design_id) {
        return Ok(Err(InstructionRefusal::AnotherDesign));
    }
    match record.snapshot.author {
        InstructionAuthor::RegisteredApp { .. } => Ok(Ok(record)),
        InstructionAuthor::Agent | InstructionAuthor::Bot => Ok(Err(InstructionRefusal::NotWrittenByUser)),
        InstructionAuthor::Unverifiable => Ok(Err(InstructionRefusal::AuthorNotVerifiable)),
    }
}

/// Order by source time, breaking timestamp ties by durable capture sequence.
/// The anchor must itself resolve for this design.
pub fn later(
    conn: &Connection,
    design_id: &str,
    after: &InstructionRef,
) -> Result<Result<Vec<InstructionRef>, InstructionRefusal>> {
    let after = stored_reference(conn, after)?;
    if let Err(reason) = resolve(conn, design_id, &after)? {
        return Ok(Err(reason));
    }
    let mut stmt = conn.prepare(
        "SELECT s.reference FROM design_instruction_snapshots s
         JOIN design_instruction_snapshots a ON a.reference = ?2
         WHERE s.design_id = ?1 AND (s.written_at, s.sequence) > (a.written_at, a.sequence)
           AND json_extract(s.snapshot, '$.author.kind') = 'registered_app'
         ORDER BY s.written_at, s.sequence",
    )?;
    let rows = stmt.query_map(params![design_id, serde_json::to_string(&after)?], |r| {
        r.get::<_, String>(0)
    })?;
    Ok(Ok(rows
        .map(|row| Ok(serde_json::from_str(&row?)?))
        .collect::<Result<_>>()?))
}

pub fn retain_reference(conn: &Connection, work_item_id: &str, reference: &InstructionRef) -> Result<()> {
    if is_enabled(conn)? {
        conn.execute(
            "INSERT OR IGNORE INTO work_item_instruction_refs VALUES (?1, ?2)",
            params![work_item_id, serde_json::to_string(reference)?],
        )?;
    }
    Ok(())
}

pub fn references_for_work_item(conn: &Connection, work_item_id: &str) -> Result<Vec<InstructionRef>> {
    let mut stmt =
        conn.prepare("SELECT reference FROM work_item_instruction_refs WHERE work_item_id = ?1 ORDER BY reference")?;
    stmt.query_map([work_item_id], |r| r.get::<_, String>(0))?
        .map(|row| Ok(serde_json::from_str(&row?)?))
        .collect()
}
