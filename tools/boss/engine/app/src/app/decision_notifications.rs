//! Compact global decision feed. Reuses the work mutation publishers so
//! every question producer and every withdrawal path share the same channel.
use super::*;
use boss_engine_storage_values::progression::{DEFAULT_REMIND_AFTER_SECS, METADATA_KEY_REMIND_AFTER_SECS};
use boss_protocol::OperatorDecisionNotification;

pub(super) use boss_rpc_session_queue::session_queue::DECISION_TOPIC as TOPIC;

fn snapshot(db: &WorkDb) -> anyhow::Result<Vec<OperatorDecisionNotification>> {
    let remind_after_secs =
        db.progression_limit(METADATA_KEY_REMIND_AFTER_SECS, u64::from(DEFAULT_REMIND_AFTER_SECS))?;
    let conn = db.connect()?;
    let mut stmt = conn.prepare(
        "SELECT q.id, json_extract(q.question_json, '$.text'), t.id, t.product_id,
                CASE WHEN t.short_id IS NULL THEN t.name
                     ELSE '#' || t.short_id || ': ' || t.name END
         FROM operator_questions q JOIN tasks t ON t.id = q.work_item_id
         WHERE q.status = 'open' AND t.deleted_at IS NULL
           AND (
             (t.status = 'blocked' AND t.blocked_reason = 'awaiting_operator_answer')
             OR COALESCE(q.question_kind, 'worker') IN ('candidate_review', 'origin_gap')
           )
         ORDER BY q.id",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok(OperatorDecisionNotification {
            remind_after_secs: Some(remind_after_secs),
            question_id: row.get(0)?,
            text: row.get(1)?,
            work_item_id: row.get(2)?,
            product_id: row.get(3)?,
            label: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The database-backed publisher belongs to app, above the queue owner.
pub(super) trait DecisionNotifications {
    fn refresh_decisions(&self, db: &WorkDb, force: bool) -> impl Future<Output = ()> + Send;
}

impl DecisionNotifications for TopicBroker {
    async fn refresh_decisions(&self, db: &WorkDb, force: bool) {
        // Serialize reads with publication: an older snapshot must never land
        // after a newer one and resurrect a closed question's reminder.
        let mut previous = self.decision_snapshot.lock().await;
        if !self.inner.lock().await.sessions_by_topic.contains_key(TOPIC) {
            return;
        }
        let questions = match snapshot(db) {
            Ok(questions) => questions,
            Err(err) => {
                tracing::error!(?err, "failed to refresh decision notifications");
                return;
            }
        };
        if !force && previous.as_ref() == Some(&questions) {
            return;
        }
        *previous = Some(questions.clone());
        self.publish(
            TOPIC,
            FrontendEventEnvelope::push(FrontendEvent::OperatorDecisionSnapshot { questions }),
        )
        .await;
    }
}
