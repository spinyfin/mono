//! Read-time presentation of durable coordinator rewrites, including existing cards.
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::WorkDb;

pub(crate) const MIGRATION_ID: &str = "20261218_1400_forwarded_question_rewrites";
pub(crate) const METADATA_KEY: &str = "forwarded_question_rewrites";

pub(crate) fn migrate(conn: &Connection) -> Result<()> {
    crate::schema_gatekeeper::wrap_open_operator_questions_forward_projection(conn)
}

/// Default-on kill switch mirrored in `metadata`. Missing rows keep rewrites on.
pub(crate) fn rewrites_enabled(conn: &Connection) -> Result<bool> {
    let value: Option<String> = conn
        .query_row("SELECT value FROM metadata WHERE key = ?1", [METADATA_KEY], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(value.as_deref() != Some("false"))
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
            warn_missing_forward_rewrite(payload["id"].as_str());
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
            "INSERT INTO metadata(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value WHERE value != excluded.value",
            params![METADATA_KEY, if enabled { "true" } else { "false" }],
        )?;
        if changed != 0 {
            tx.execute("INSERT INTO board_changes(source) VALUES ('metadata')", [])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Read the mirrored `forwarded_question_rewrites` kill switch (defaults on).
    pub fn forwarded_question_rewrites_enabled(&self) -> Result<bool> {
        let conn = self.connect()?;
        rewrites_enabled(&conn)
    }
}

fn warn_missing_forward_rewrite(question_id: Option<&str>) {
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let key = question_id.unwrap_or("").to_owned();
    let first = SEEN
        .get_or_init(|| Mutex::new(HashSet::new()))
        .lock()
        .map(|mut seen| seen.insert(key))
        .unwrap_or(true);
    if first {
        tracing::warn!(question_id, "Forwarded question has no rewrite; using legacy card text");
    } else {
        tracing::debug!(question_id, "Forwarded question has no rewrite; using legacy card text");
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
