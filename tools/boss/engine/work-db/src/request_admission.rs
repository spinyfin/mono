//! Database context and persistence for the shared, pure admission function.

use crate::*;
use boss_engine_proposal_validation::{AdmittedRequest, RequestAdmissionRules, admit_request};
use boss_protocol::{OperatorQuestion, RequestProducer, RequestSubject};

const SHADOW_FLAG: &str = "request_admission_shadow";

#[work_db_boundary::instrument]
impl WorkDb {
    /// Mirror the runtime kill switch into the question writers' transaction.
    pub fn set_request_admission_shadow(&self, enabled: bool) -> Result<()> {
        self.connect()?.execute(
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![SHADOW_FLAG, enabled.to_string()],
        )?;
        Ok(())
    }
}

fn shadow_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [SHADOW_FLAG], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value.as_deref() != Some("false"))
}

fn clear_request_in_tx(conn: &Connection, question_id: &str) -> Result<()> {
    // A rewritten or promoted row must not keep fields for its previous text.
    conn.execute(
        "UPDATE operator_questions SET request_json = NULL WHERE id = ?1",
        [question_id],
    )?;
    Ok(())
}

pub(crate) fn admit_in_tx(
    conn: &Connection,
    work_item_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
    rules: RequestAdmissionRules<'_>,
) -> Result<AdmittedRequest> {
    let (mut pr_url, kind): (Option<String>, String) =
        conn.query_row("SELECT pr_url, kind FROM tasks WHERE id = ?1", [work_item_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    if kind == "revision" && pr_url.as_deref().is_none_or(str::is_empty) {
        let root = crate::chain_helpers::chain_root(conn, work_item_id)?;
        pr_url = conn.query_row("SELECT pr_url FROM tasks WHERE id = ?1", [root], |row| row.get(0))?;
    }
    admit_request(
        question,
        Some(RequestSubject::WorkItem {
            work_item_id: work_item_id.into(),
            pr_url,
        }),
        producer,
        rules,
    )
    .map_err(anyhow::Error::msg)
}

/// Persist only a value produced by admission, inside the question writer's
/// transaction. The original question JSON and its rendering are unchanged.
pub(crate) fn store_in_tx(conn: &Connection, question_id: &str, admitted: &AdmittedRequest) -> Result<()> {
    if !shadow_enabled(conn)? {
        return clear_request_in_tx(conn, question_id);
    }
    let fields = admitted.fields();
    let (kind, key) = fields
        .subject
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("A stored request needs a subject"))?
        .kind_and_key();
    conn.execute(
        "UPDATE operator_questions SET request_json = ?2, subject_kind = ?3, subject_key = ?4 WHERE id = ?1",
        params![question_id, serde_json::to_string(fields)?, kind, key],
    )?;
    Ok(())
}

pub(crate) fn worker_producer(conn: &Connection, execution_id: &str) -> Result<RequestProducer> {
    Ok(match query_execution(conn, execution_id)?.map(|e| e.kind) {
        Some(ExecutionKind::PrReview | ExecutionKind::PrReviewGuide) => RequestProducer::Reviewer,
        _ => RequestProducer::Worker,
    })
}

pub(crate) fn shadow_in_tx(
    conn: &Connection,
    work_item_id: &str,
    question_id: &str,
    question: &OperatorQuestion,
    producer: RequestProducer,
) -> Result<()> {
    if !shadow_enabled(conn)? {
        return clear_request_in_tx(conn, question_id);
    }
    let (complete_item_on_yes, payload): (bool, Option<String>) = conn.query_row(
        "SELECT q.complete_item_on_yes, p.payload_json FROM operator_questions q
         LEFT JOIN worker_proposals p ON p.id = q.proposal_id WHERE q.id = ?1",
        [question_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let actions = payload
        .as_deref()
        .map(boss_protocol::run_done_answer_actions)
        .transpose()
        .map_err(anyhow::Error::msg)?
        .unwrap_or_default();
    let admitted = admit_in_tx(
        conn,
        work_item_id,
        question,
        producer,
        RequestAdmissionRules::ShadowWithWiring(boss_protocol::GatekeeperCardWiring {
            bound_actions: &actions,
            complete_item_on_yes,
            is_raise_card: false,
        }),
    )?;
    store_in_tx(conn, question_id, &admitted)
}
