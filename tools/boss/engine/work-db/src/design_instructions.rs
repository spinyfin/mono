//! Transactional adapters for durable instruction evidence. Approval and
//! scope-review policy deliberately do not consume these records yet.

use super::*;
use boss_design_instructions as evidence;
pub use evidence::{InstructionAuthor, InstructionRef, InstructionRefusal, InstructionSnapshot, ResolvedInstruction};

mod sources;
#[cfg(test)]
mod tests;

pub(crate) fn capture_comment(conn: &Connection, comment: &WorkComment, author: InstructionAuthor) -> Result<()> {
    if !evidence::is_enabled(conn)? {
        return Ok(());
    }
    if let Some(snapshot) = sources::comment(conn, &comment.id, author)? {
        evidence::capture(conn, &snapshot)?;
    }
    Ok(())
}

pub(crate) fn capture_answer(conn: &Connection, question_id: &str, author: InstructionAuthor) -> Result<()> {
    if !evidence::is_enabled(conn)? {
        return Ok(());
    }
    if let Some(snapshot) = sources::answer(conn, question_id, author)? {
        conn.execute(
            "INSERT OR IGNORE INTO design_instruction_edits SELECT reference FROM design_instruction_snapshots
             WHERE json_extract(reference, '$.kind') = 'question_answer'
               AND json_extract(reference, '$.question_id') = ?1",
            [question_id],
        )?;
        evidence::capture(conn, &snapshot)?;
    }
    Ok(())
}

pub(crate) fn capture_work_item(
    conn: &Connection,
    id: &str,
    author: InstructionAuthor,
    written_at: &str,
) -> Result<()> {
    if !evidence::is_enabled(conn)? {
        return Ok(());
    }
    let reference = InstructionRef::WorkItemInstruction {
        work_item_id: id.to_owned(),
        instruction_id: next_id("ins"),
    };
    if let Some(snapshot) = sources::work_item(conn, &reference, author, written_at.parse()?)? {
        evidence::capture(conn, &snapshot)?;
        evidence::retain_reference(conn, id, &reference)?;
    }
    Ok(())
}

pub(crate) fn retain_pr_reference(conn: &Connection, id: &str, via: &str) -> Result<()> {
    if let Some(reference) = evidence::github::reference_from_created_via(via) {
        evidence::retain_reference(conn, id, &reference)?;
    }
    Ok(())
}

pub(crate) fn retain_comment_reference(conn: &Connection, task_id: &str, comment_id: &str) -> Result<()> {
    evidence::retain_reference(
        conn,
        task_id,
        &InstructionRef::DesignComment {
            comment_id: comment_id.to_owned(),
        },
    )
}

impl WorkDb {
    pub fn set_verified_design_instructions_enabled(&self, enabled: bool) -> Result<()> {
        self.set_metadata(evidence::FLAG, if enabled { "true" } else { "false" })
    }

    pub fn instruction_references(&self, work_item_id: &str) -> Result<Vec<InstructionRef>> {
        evidence::references_for_work_item(&*self.connect()?, work_item_id)
    }

    /// Captured answer events for this operator question or attention, oldest first.
    pub fn captured_answer_references(&self, question_id: &str) -> Result<Vec<InstructionRef>> {
        evidence::answer_references_for_question(&*self.connect()?, question_id)
    }

    /// The only resolution entry point. Local source existence and contents
    /// are checked in a transaction; PR evidence is read on demand, never polled.
    pub async fn resolve_design_instruction(
        &self,
        design_id: &str,
        reference: &InstructionRef,
    ) -> Result<Result<ResolvedInstruction, InstructionRefusal>> {
        if !evidence::is_enabled(&*self.connect()?)? {
            return Ok(Err(InstructionRefusal::AuthorNotVerifiable));
        }
        let github = if matches!(reference, InstructionRef::PullRequestConversationComment { .. }) {
            Some(evidence::github::fetch(reference).await?)
        } else {
            None
        };
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut current = match github {
            Some(snapshot) => snapshot,
            None => sources::local(&tx, reference)?,
        };
        if let Some(snapshot) = current.as_mut()
            && matches!(reference, InstructionRef::PullRequestConversationComment { .. })
        {
            sources::bind_pull_request(&tx, snapshot)?;
        }
        let Some(current) = current else {
            return Ok(Err(InstructionRefusal::Missing));
        };
        // An id-less question reference names the latest captured event. Capturing
        // it would insert a new unverifiable snapshot under that exact reference.
        if !matches!(reference, InstructionRef::QuestionAnswer { answer_id: None, .. }) {
            evidence::capture(&tx, &current)?;
        }
        let result = evidence::resolve(&tx, design_id, reference)?;
        tx.commit()?;
        Ok(result)
    }

    /// Only verified user records on the same design, in source-time order.
    pub async fn later_design_instructions(
        &self,
        design_id: &str,
        after: &InstructionRef,
    ) -> Result<Result<Vec<ResolvedInstruction>, InstructionRefusal>> {
        if let Err(reason) = self.resolve_design_instruction(design_id, after).await? {
            return Ok(Err(reason));
        }
        let references = match evidence::later(&*self.connect()?, design_id, after)? {
            Ok(references) => references,
            Err(reason) => return Ok(Err(reason)),
        };
        let mut records = Vec::new();
        for reference in references {
            if let Ok(record) = self.resolve_design_instruction(design_id, &reference).await? {
                records.push(record);
            }
        }
        Ok(Ok(records))
    }
}
