//! Work-db integration for request admission.
//!
//! Builds the engine-side subject from caller context, runs the one admission
//! function from `boss-engine-proposal-validation`, and refreshes the stored
//! producer when a resolution path (for example fail-open passthrough) changes
//! who raised the card.

use super::*;
use boss_engine_proposal_validation::{AdmissionInput, AdmissionPolicy, AdmittedRequest, admit_request};
use boss_protocol::{GatekeeperCardWiring, OperatorQuestion, RequestProducer, RequestSubject};

/// The engine-set subject for a work item: its canonical id plus the bound PR
/// when there is one. Never derived from question text.
pub(crate) fn subject_for_task(task: &Task) -> RequestSubject {
    RequestSubject::work_item(task.id.clone(), task.pr_url.clone())
}

/// The subject for a work-item id that is not already loaded. Falls back to
/// the id alone if the row is gone; admission still records the subject.
pub(crate) fn subject_for_work_item_id(conn: &Connection, work_item_id: &str) -> RequestSubject {
    let pr_url = query_task(conn, work_item_id)
        .ok()
        .flatten()
        .and_then(|task| task.pr_url);
    RequestSubject::work_item(work_item_id, pr_url)
}

/// Admit a worker-raised question at its insert. The upstream proposal path
/// already ran the existing lints, so this only records the shadow verdict.
pub(crate) fn admit_worker_question(
    task: &Task,
    question: &OperatorQuestion,
    producer: RequestProducer,
) -> Result<AdmittedRequest> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_task(task)),
        producer,
        policy: AdmissionPolicy::worker_insert(),
        wiring: None,
    })
    .map_err(anyhow::Error::msg)
}

/// Admit a background-reviewer card at its insert, preserving the card
/// validator's existing hard refusals.
pub(crate) fn admit_reviewer_card(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
) -> Result<AdmittedRequest> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_work_item_id(conn, work_item_id)),
        producer,
        policy: AdmissionPolicy::reviewer_card(),
        wiring: None,
    })
    .map_err(anyhow::Error::msg)
}

/// Admit a reviewer card and enforce the wired-effects validator where the
/// caller already enforces it. Both checks stay hard refusals; the new
/// contract lints remain shadow.
pub(crate) fn admit_reviewer_card_with_wiring(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
    wiring: Option<GatekeeperCardWiring<'_>>,
) -> Result<AdmittedRequest> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_work_item_id(conn, work_item_id)),
        producer,
        policy: AdmissionPolicy::reviewer_card(),
        wiring,
    })
    .map_err(anyhow::Error::msg)
}

/// Run the wired-effects hard check at its original position in a resolution
/// path that has already admitted the card. This keeps the pre-existing error
/// precedence between the card rules and the site's own checks.
pub(crate) fn check_reviewer_card_wiring(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
    wiring: GatekeeperCardWiring<'_>,
) -> Result<()> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_work_item_id(conn, work_item_id)),
        producer,
        policy: AdmissionPolicy::none(),
        wiring: Some(wiring),
    })
    .map(|_| ())
    .map_err(anyhow::Error::msg)
}

/// Admit an engine-authored card at its insert. These cards still pass the
/// existing card validator, but their producer is the engine.
pub(crate) fn admit_engine_card(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
) -> Result<AdmittedRequest> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_work_item_id(conn, work_item_id)),
        producer: RequestProducer::Engine,
        policy: AdmissionPolicy::reviewer_card(),
        wiring: None,
    })
    .map_err(anyhow::Error::msg)
}

/// Origin-gap cards also enforce `validate_no_cli_instructions` today.
pub(crate) fn admit_reviewer_card_with_cli(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
) -> Result<AdmittedRequest> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_work_item_id(conn, work_item_id)),
        producer,
        policy: AdmissionPolicy::reviewer_card_with_cli(),
        wiring: None,
    })
    .map_err(anyhow::Error::msg)
}

/// Re-derive request fields for a question whose text was already admitted.
/// Used when the caller needs the stored value for a final text (for example
/// after the engine appends a scope note) without re-running hard checks.
pub(crate) fn derive_request(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
) -> Result<AdmittedRequest> {
    admit_request(AdmissionInput {
        question,
        subject: Some(subject_for_work_item_id(conn, work_item_id)),
        producer,
        policy: AdmissionPolicy::none(),
        wiring: None,
    })
    .map_err(anyhow::Error::msg)
}

/// Re-admit an already stored question under a new producer. Used when a
/// resolution path changes who raised the card without changing its text
/// (fail-open passthrough). The verdict is recomputed so measurement by
/// producer stays accurate.
pub(crate) fn refresh_request_producer(conn: &Connection, question_id: &str, producer: RequestProducer) -> Result<()> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT question_json, work_item_id FROM operator_questions WHERE id = ?1",
            [question_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((question_json, work_item_id)) = row else {
        return Ok(());
    };
    let question: OperatorQuestion = serde_json::from_str(&question_json)?;
    let subject = subject_for_work_item_id(conn, &work_item_id);
    let admitted = admit_request(AdmissionInput {
        question: &question,
        subject: Some(subject),
        producer,
        policy: AdmissionPolicy::none(),
        wiring: None,
    })
    .map_err(anyhow::Error::msg)?;
    conn.execute(
        "UPDATE operator_questions SET request_json = ?2 WHERE id = ?1",
        params![question_id, admitted.request_json()?],
    )?;
    Ok(())
}
