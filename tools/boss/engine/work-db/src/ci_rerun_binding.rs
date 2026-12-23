//! Which owner cards may carry a bound CI re-run (`ci_rerun_on_yes`), and which
//! answers approve it.

use anyhow::Result;
use boss_protocol::{AnswerAction, OperatorAnswer, OperatorAnswerType};
use rusqlite::{Connection, OptionalExtension, params};

use crate::WorkDb;

/// Metadata key mirroring the `multiple_choice_ci_rerun` kill switch.
const MULTIPLE_CHOICE_CI_RERUN_METADATA_KEY: &str = "multiple_choice_ci_rerun";

pub(crate) fn multiple_choice_ci_rerun_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row(
            "SELECT value FROM metadata WHERE key = ?1",
            [MULTIPLE_CHOICE_CI_RERUN_METADATA_KEY],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

/// Whether a forwarded card of `answer_type` can carry a CI re-run binding.
///
/// The option that runs the re-run must not also carry a board change
/// (`bound_actions`): the owner's one answer approves exactly one effect.
/// Actions bound to the card's other options do not matter.
pub(crate) fn can_bind_on_forward(
    conn: &Connection,
    answer_type: &OperatorAnswerType,
    bound_actions: &[AnswerAction],
) -> Result<bool> {
    Ok(match answer_type {
        OperatorAnswerType::YesNo => bound_actions.is_empty(),
        OperatorAnswerType::MultipleChoice { .. } => {
            multiple_choice_ci_rerun_enabled(conn)?
                && answer_type
                    .ci_rerun_choice()
                    .is_some_and(|choice| bound_actions.iter().all(|bound| bound.answer != choice))
        }
        _ => false,
    })
}

/// Whether `answer` approves the CI re-run bound to a card of `answer_type`,
/// honouring the multiple-choice kill switch.
pub(crate) fn answer_approves(
    conn: &Connection,
    answer_type: &OperatorAnswerType,
    answer: &OperatorAnswer,
) -> Result<bool> {
    if !answer_type.answer_approves_ci_rerun(answer) {
        return Ok(false);
    }
    Ok(!matches!(answer_type, OperatorAnswerType::MultipleChoice { .. }) || multiple_choice_ci_rerun_enabled(conn)?)
}

impl WorkDb {
    /// Mirror `multiple_choice_ci_rerun` into the transactional read model.
    /// Missing metadata defaults to `true` (matching the default-on kill switch).
    pub fn set_multiple_choice_ci_rerun(&self, enabled: bool) -> Result<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![MULTIPLE_CHOICE_CI_RERUN_METADATA_KEY, enabled.to_string()],
        )?;
        Ok(())
    }

    /// Whether `answer` approves the CI re-run bound to a card of
    /// `answer_type`.
    pub fn answer_approves_ci_rerun(&self, answer_type: &OperatorAnswerType, answer: &OperatorAnswer) -> Result<bool> {
        let conn = self.connect()?;
        answer_approves(&conn, answer_type, answer)
    }
}
