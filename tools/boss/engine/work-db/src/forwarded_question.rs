//! Read-time presentation of durable coordinator rewrites, including existing cards.
use anyhow::{Context, Result};
use rusqlite::{Connection, TransactionBehavior};
use serde_json::Value;

use crate::WorkDb;

pub(crate) const MIGRATION_ID: &str = "20261218_1400_forwarded_question_rewrites";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    let sql: String = conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'view' AND name = 'open_operator_questions'",
        [],
        |row| row.get(0),
    )?;
    let (_, select) = sql.split_once(" AS").context("open question view has no SELECT")?;
    conn.execute_batch(&format!(
        "DROP VIEW open_operator_questions;
         CREATE VIEW open_operator_questions AS
         WITH legacy AS ({})
         SELECT legacy.work_item_id, json_patch(legacy.view_json, json_object(
             '_forward_enabled', COALESCE((SELECT value FROM metadata WHERE key = 'forwarded_question_rewrites'), 'true') != 'false',
             '_forward_resolution', json((SELECT json_extract(a.detail_json, '$.resolution')
                 FROM gatekeeper_actions a
                 WHERE a.gatekeeper_event_id = json_extract(legacy.view_json, '$.provenance.gatekeeper_event_id')
                   AND json_extract(a.detail_json, '$.resolution.outcome') = 'forward'
                 ORDER BY a.created_at DESC, a.rowid DESC LIMIT 1))
         )) AS view_json FROM legacy;",
        select.trim().trim_end_matches(';'),
    ))?;
    Ok(())
}

/// Private SQL inputs never leave the engine; every client receives the same primary prose.
pub(crate) fn parse(json: &str) -> serde_json::Result<boss_protocol::OperatorQuestionView> {
    let mut payload: Value = serde_json::from_str(json)?;
    if payload["_forward_enabled"] == 1 && payload["provenance"]["origin"] == "rewritten" {
        let resolution = &payload["_forward_resolution"];
        let rewrite = resolution["text"]
            .as_str()
            .zip(resolution["explanation"].as_str())
            .filter(|(text, explanation)| !text.trim().is_empty() && !explanation.trim().is_empty())
            .map(|(text, explanation)| (text.to_owned(), explanation.to_owned()));
        if let Some((text, explanation)) = rewrite {
            if !payload["provenance"]["original_question"].is_object() {
                payload["provenance"]["original_question"] = serde_json::json!({
                    "text": payload["text"], "explanation": payload["explanation"],
                    "run_summary": payload["run_summary"],
                });
            }
            payload["run_summary"] = Value::Null;
            payload["text"] = text.into();
            payload["explanation"] = explanation.into();
            payload["provenance"]["forwarded_rewrite"] = true.into();
        } else {
            tracing::warn!(
                question_id = payload["id"].as_str(),
                "Forwarded question has no rewrite; using legacy card text"
            );
        }
    }
    let mut view: boss_protocol::OperatorQuestionView = serde_json::from_value(payload)?;
    if view.provenance.as_ref().is_some_and(|p| p.forwarded_rewrite) {
        crate::finding_confirmation::present_operator_question_view(&mut view);
        if view
            .answer_type
            .scope_deferral()
            .is_some_and(|scope| scope.required_by_original_brief)
        {
            view.explanation = with_required_scope_notice(&view.explanation);
        }
    }
    Ok(view)
}

impl WorkDb {
    /// Mirror the kill switch and invalidate retained board projections in
    /// the same transaction, so toggling it requires no task edit or restart.
    pub fn set_forwarded_question_rewrites(&self, enabled: bool) -> Result<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "INSERT INTO metadata(key, value) VALUES ('forwarded_question_rewrites', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
            [if enabled { "true" } else { "false" }],
        )?;
        if changed != 0 {
            tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Preserve the engine's required-scope disclosure alongside coordinator-authored prose.
pub(crate) fn with_required_scope_notice(explanation: &str) -> String {
    if explanation.contains("The original brief required this.") {
        explanation.to_owned()
    } else if let Some(rest) = explanation.strip_prefix("Context:\n") {
        format!("Context:\nThe original brief required this. {rest}")
    } else {
        format!("The original brief required this.\n\n{explanation}")
    }
}

#[cfg(test)]
#[path = "forwarded_question_tests.rs"]
mod tests;
